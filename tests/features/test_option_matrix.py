"""What every option flag does, alone and in pairs, per function.

The ``option`` argument of ``loads``, ``loads_all``, ``dumps`` and ``to_json``
is a bitmask of ``OPT_*`` flags. A value that is no such bitmask (a bit no
flag uses, a negative or too large int, a bool) raises. So does a bitmask that
asks for something the call cannot do: a flag the function does not take, two
flags that contradict each other, a modifier without the flag it modifies, and
a flag that does nothing in the mode the load selects. The pairs that are
allowed but still combine in a way of their own, such as FLOW_STYLE with
INDENT_4, are pinned below.

``FLAGS`` is the spec: which functions take each flag. The rules on top of it
are four short tables, ``CONFLICTS``, ``MODIFIERS``, ``NOT_FOR_ROUND_TRIP``
and ``WRITE_STYLE_ON_LOAD``, and everything else is derived from those. The
markers further down say what each flag does when it acts; the shared plumbing
lives in ``tests/option_matrix.py``.
"""

from __future__ import annotations

import asyncio
import dataclasses
import datetime as dt
import enum
import functools
import io
import itertools
import operator
import re
import sys
from collections.abc import Callable
from typing import NamedTuple

import pytest

import yamlrocks
from option_matrix import field, logged, misannotated, output_marker, plain

try:
    import numpy
except ImportError:  # The free-threaded job installs no numpy.
    numpy = None

LOADS = "loads"
LOADS_ALL = "loads_all"
DUMPS = "dumps"
TO_JSON = "to_json"
FUNCTIONS = (LOADS, LOADS_ALL, DUMPS, TO_JSON)

READ = frozenset({LOADS, LOADS_ALL})
WRITE = frozenset({DUMPS, TO_JSON})
# `loads_all` takes no `include_dir`, so the include, secret and env var flags
# and their modifiers belong to `loads` alone.
LOADS_ONLY = frozenset({LOADS})
DUMPS_ONLY = frozenset({DUMPS})
# The schema flags pick the schema to read with, and on `dumps` the schema to
# quote for. The write style flags are stored by a round-trip load for later
# edits, and `dumps` uses them directly.
READ_AND_DUMPS = READ | DUMPS_ONLY

# The spec. Every flag the library exports, in bit order, with the functions
# that take it. A function not listed raises on the flag.
FLAGS: dict[str, frozenset[str]] = {
    "YAML_1_1": READ_AND_DUMPS,
    "PYYAML_COMPAT": READ_AND_DUMPS,
    "UPGRADE_1_1": READ,
    "YAML_1_1_WARN": READ,
    "ROUND_TRIP": READ,
    "ANNOTATED": READ,
    "ANNOTATE_NUMBERS": READ,
    "INCLUDES": LOADS_ONLY,
    "INCLUDE_DIR_RECURSIVE": LOADS_ONLY,
    "SECRETS": LOADS_ONLY,
    "ENV_VAR": LOADS_ONLY,
    "SECRET_NOT_FOUND_WARN": LOADS_ONLY,
    "ENV_VAR_NOT_FOUND_WARN": LOADS_ONLY,
    "PASSTHROUGH_TAG": READ,
    "DUPLICATE_KEYS_ERROR": READ,
    "DUPLICATE_KEYS_WARN": READ,
    "REJECT_COMPLEX_KEYS": READ,
    "INDENT_2": WRITE,
    "INDENT_4": WRITE,
    "INDENTLESS_SEQUENCES": DUMPS_ONLY,
    "FLOW_STYLE": DUMPS_ONLY,
    "SORT_KEYS": WRITE,
    "EXPLICIT_START": DUMPS_ONLY,
    "EXPLICIT_END": DUMPS_ONLY,
    "SINGLE_QUOTES": READ_AND_DUMPS,
    "NULL_AS_KEYWORD": READ_AND_DUMPS,
    "NULL_AS_TILDE": READ_AND_DUMPS,
    "SERIALIZE_NUMPY": WRITE,
    "PASSTHROUGH_DATETIME": WRITE,
    "PASSTHROUGH_DATACLASS": WRITE,
    "OMIT_MICROSECONDS": WRITE,
    "NAIVE_UTC": WRITE,
    "UTC_Z": WRITE,
    "TIMESTAMPS": READ,
}

# Flags that apply to a function but only name what it does anyway. `dumps`
# indents by 2 already, and the ruamel migration guide documents OPT_INDENT_2 as
# the way to say so. It is valid there, so the rules must not reject it, but it
# changes nothing.
NAMES_THE_DEFAULT = frozenset({(DUMPS, "INDENT_2")})

# What a function raises on a flag that does not apply to it. Every other rule
# below raises the same.
INAPPLICABLE_FLAG_ERROR = yamlrocks.YAMLRocksOptionError

# Pairs that contradict each other, with the exact message. They raise
# wherever both flags apply.
CONFLICTS: dict[frozenset[str], str] = {
    frozenset({"YAML_1_1", "PYYAML_COMPAT"}): (
        "OPT_YAML_1_1 and OPT_PYYAML_COMPAT cannot be combined: OPT_PYYAML_COMPAT "
        "already is a variant of YAML 1.1, so drop OPT_YAML_1_1"
    ),
    frozenset({"ROUND_TRIP", "ANNOTATED"}): (
        "OPT_ROUND_TRIP and OPT_ANNOTATED cannot be combined: a load returns a "
        "round-trip document or annotated values, not both"
    ),
    frozenset({"DUPLICATE_KEYS_ERROR", "DUPLICATE_KEYS_WARN"}): (
        "OPT_DUPLICATE_KEYS_ERROR and OPT_DUPLICATE_KEYS_WARN cannot be combined: "
        "a repeated key either raises or logs a warning"
    ),
    frozenset({"INDENT_2", "INDENT_4"}): (
        "OPT_INDENT_2 and OPT_INDENT_4 cannot be combined: pick one indent"
    ),
    frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE"}): (
        "OPT_NULL_AS_KEYWORD and OPT_NULL_AS_TILDE are mutually exclusive"
    ),
    frozenset({"INDENTLESS_SEQUENCES", "FLOW_STYLE"}): (
        "OPT_INDENTLESS_SEQUENCES and OPT_FLOW_STYLE cannot be combined: flow "
        "style writes no block sequences"
    ),
    **{
        frozenset({"PASSTHROUGH_DATETIME", name}): (
            f"OPT_PASSTHROUGH_DATETIME and OPT_{name} cannot be combined: the "
            "default hook formats dates and times instead"
        )
        for name in ("OMIT_MICROSECONDS", "NAIVE_UTC", "UTC_Z")
    },
}

# Modifiers, with the flag each one modifies. A modifier without it raises.
MODIFIERS: dict[str, str] = {
    "ANNOTATE_NUMBERS": "ANNOTATED",
    "INCLUDE_DIR_RECURSIVE": "INCLUDES",
    "SECRET_NOT_FOUND_WARN": "SECRETS",
    "ENV_VAR_NOT_FOUND_WARN": "ENV_VAR",
    "UPGRADE_1_1": "ROUND_TRIP",
}
# What the message of a modifier adds after the flag it needs, when anything.
MODIFIER_HINTS: dict[str, str] = {
    "UPGRADE_1_1": "for a plain 1.1 read, use OPT_YAML_1_1",
}

# Load flags about Python values, which a round-trip document has none of: it
# keeps tags and keys as written. Next to ROUND_TRIP they raise.
NOT_FOR_ROUND_TRIP = frozenset({"PASSTHROUGH_TAG", "REJECT_COMPLEX_KEYS"})
# Write styles a load only stores on a round-trip document, for later edits.
# On a load without ROUND_TRIP they raise.
WRITE_STYLE_ON_LOAD = frozenset({"SINGLE_QUOTES", "NULL_AS_KEYWORD", "NULL_AS_TILDE"})

# The rules in the order they are checked. A call that breaks several raises
# for the first.
RULES = ("inapplicable", "conflict", "orphan", "mode")
# What the message of each rule starts with or contains, to tell them apart.
RULE_PATTERNS = {
    "inapplicable": r"^{function}\(\) does not take OPT_",
    "conflict": r"^OPT_\w+ and OPT_\w+ (cannot be combined|are mutually exclusive)",
    "orphan": r"^OPT_\w+ needs OPT_",
    "mode": (
        r"^OPT_\w+.* (does|do) not apply with OPT_ROUND_TRIP"
        r"|^OPT_\w+.* only (applies|apply) to a load with OPT_ROUND_TRIP"
    ),
}

# The flags that pick which load path runs, rather than what the data is.
PATH_FLAGS = frozenset({"ROUND_TRIP", "ANNOTATED"})
LOAD_PATHS = {
    "plain": frozenset(),
    "annotated": frozenset({"ANNOTATED"}),
    "round_trip": frozenset({"ROUND_TRIP"}),
}

ENV_NAME = "YAMLROCKS_OPTION_MATRIX"
MISSING_ENV_NAME = "YAMLROCKS_OPTION_MATRIX_UNSET"

# One document that gives most read flags something to do: 1.1 only syntax
# (`yes`, a bare `y` that only strict 1.1 reads as a boolean, an octal and a
# sexagesimal), timestamps next to a quoted one, nulls written two ways,
# nesting with an int and a float, a tag, a string that needs quotes, and the
# include, secret and env var tags (plain strings unless their flag is on).
DOCUMENT = f"""\
enabled: yes
letter: y
mask: 0777
elapsed: 1:30
when: 2024-01-15
at: 2024-01-15T13:30:45Z
quoted_day: "2024-01-15"
nothing: null
blank:
nested:
  list: [1, two, {{three: 3.5}}]
  map: {{inner: value}}
tagged: !custom thing
quoted: "a: b"
part: !include part.yaml
items: !include_dir_list items
secret: !secret password
env: !env_var {ENV_NAME}
with_default: !env_var {MISSING_ENV_NAME} fallback
"""

# What a round-trip document gets assigned before it is written, so the write
# style a load stores shows up in the output.
EDIT = {"nothing": None, "quoted": "a: b", "list": [1, 2]}


@dataclasses.dataclass
class Point:
    """A dataclass for `dumps` and `to_json` to serialize."""

    x: int
    y: int


# One value that gives most write flags something to do: None at two depths,
# nesting, unsorted keys, every datetime type with microseconds (a naive and a
# UTC datetime, a date, a time), a dataclass, strings a 1.1 reader would not
# read back as strings, and a numpy array and scalar when numpy is installed.
VALUE = {
    "zeta": None,
    "alpha": {"nested": [1, "two", {"three": None}], "flag": "yes", "letter": "y"},
    # A timestamp-shaped string, which only a schema with timestamps quotes.
    "stamp": "2024-01-15",
    # A sexagesimal string, which any 1.1 schema quotes.
    "elapsed": "10:20:30",
    "quoted": "a: b",
    "naive": dt.datetime(2024, 1, 15, 13, 30, 45, 123456),
    "aware": dt.datetime(2024, 1, 15, 13, 30, 45, 123456, tzinfo=dt.UTC),
    "day": dt.date(2024, 1, 15),
    "clock": dt.time(13, 30, 45, 123456),
    "point": Point(1, 2),
}
if numpy is not None:
    VALUE["array"] = numpy.array([1, 2])
    VALUE["scalar"] = numpy.int64(5)


def fallback(obj):
    """The `default` hook, for what a passthrough flag hands over."""
    return f"fallback {type(obj).__name__}"


def bit(name):
    """The value of the flag called `name`."""
    return getattr(yamlrocks, f"OPT_{name}")


def combine(names):
    """The option value with every flag in `names` set."""
    option = 0
    for name in names:
        option |= bit(name)
    return option


def names_in(option):
    """The names of the flags set in `option`."""
    return frozenset(name for name in FLAGS if option & bit(name))


def inert(function, name):
    """Whether flag `name` leaves the result of `function` as it is."""
    return function not in FLAGS[name] or (function, name) in NAMES_THE_DEFAULT


def listed(items, word):
    """`items` as a message lists them: `a`, `a or b`, `a, b or c`."""
    *head, last = items
    return f"{', '.join(head)} {word} {last}" if head else last


def broken_rule(function, names):
    """The first rule the flags in `names` break on `function`, or None."""
    if any(function not in FLAGS[name] for name in names):
        return "inapplicable"

    if any(pair <= names for pair in CONFLICTS):
        return "conflict"

    if any(
        modifier in names and needed not in names
        for modifier, needed in MODIFIERS.items()
    ):
        return "orphan"

    if function in READ:
        round_trip = "ROUND_TRIP" in names
        if round_trip and names & NOT_FOR_ROUND_TRIP:
            return "mode"
        if not round_trip and names & WRITE_STYLE_ON_LOAD:
            return "mode"

    return None


def expected_error(function, option):
    """The exception `function` raises under `option`, or None."""
    return INAPPLICABLE_FLAG_ERROR if broken_rule(function, names_in(option)) else None


def rule_pattern(function, option):
    """The pattern of the message for the first rule `option` breaks on `function`."""
    rule = broken_rule(function, names_in(option))
    return RULE_PATTERNS[rule].format(function=function)


# The exact message of a mode rule, for one flag.
NOT_FOR_ROUND_TRIP_MESSAGE = (
    "OPT_{name} does not apply with OPT_ROUND_TRIP: a round-trip document keeps "
    "tags and keys as written"
)
WRITE_STYLE_ON_LOAD_MESSAGE = (
    "OPT_{name} only applies to a load with OPT_ROUND_TRIP, where it sets how "
    "edits are written"
)


def raising_combinations():
    """The smallest combination breaking each rule but the first, per function, with its exact message."""
    for function in FUNCTIONS:
        for pair, message in CONFLICTS.items():
            if all(function in FLAGS[name] for name in pair):
                yield function, pair, message

        for modifier, needed in MODIFIERS.items():
            if function in FLAGS[modifier]:
                message = f"OPT_{modifier} needs OPT_{needed}"
                if modifier in MODIFIER_HINTS:
                    message += f": {MODIFIER_HINTS[modifier]}"
                yield function, frozenset({modifier}), message

        if function not in READ:
            continue

        for name in sorted(NOT_FOR_ROUND_TRIP):
            message = NOT_FOR_ROUND_TRIP_MESSAGE.format(name=name)
            yield function, frozenset({name, "ROUND_TRIP"}), message

        for name in sorted(WRITE_STYLE_ON_LOAD):
            message = WRITE_STYLE_ON_LOAD_MESSAGE.format(name=name)
            yield function, frozenset({name}), message


# The flag combinations that raise past the per-function table, with the
# exact message each gives.
RAISING_COMBINATIONS: list[tuple[str, frozenset[str], str]] = list(
    raising_combinations()
)


@pytest.fixture(scope="module")
def config_dir(tmp_path_factory):
    """A directory with an include, a directory include, secrets and the env var set."""
    directory = tmp_path_factory.mktemp("option_matrix")
    (directory / "secrets.yaml").write_text("password: hunter2\n")
    (directory / "part.yaml").write_text("from: part\n")
    (directory / "items" / "sub").mkdir(parents=True)
    (directory / "items" / "top.yaml").write_text("top\n")
    # Only a recursive directory include finds this one.
    (directory / "items" / "sub" / "deep.yaml").write_text("deep\n")

    with pytest.MonkeyPatch.context() as patch:
        patch.setenv(ENV_NAME, "from the environment")
        patch.delenv(MISSING_ENV_NAME, raising=False)
        yield directory


# The flags `include_dir` serves: `loads` refuses the argument without one.
INCLUDE_DIR_FLAGS = yamlrocks.OPT_INCLUDES | yamlrocks.OPT_SECRETS


def include_dir_for(option, config_dir):
    """`config_dir` when `option` sets a flag that looks there, else None.

    An option that is no int, or one that answers `__index__` only once, gets
    the directory unread: `loads` refuses that option before it looks at any
    argument.
    """
    if option is None:
        return None

    if isinstance(option, IndexOnce):
        return config_dir

    try:
        bits = operator.index(option)
    except TypeError:
        return config_dir

    return config_dir if bits & INCLUDE_DIR_FLAGS else None


def call(function, option, config_dir, *, document=DOCUMENT, second=None, value=VALUE):
    """Call `function` under `option` on the shared input, or the one given."""
    if function == LOADS:
        include_dir = include_dir_for(option, config_dir)
        return yamlrocks.loads(document, option=option, include_dir=include_dir)

    if function == LOADS_ALL:
        # Two documents, the same one twice unless told otherwise, so a flag
        # has to reach past the first.
        stream = f"---\n{document}---\n{document if second is None else second}"
        documents = yamlrocks.loads_all(stream, option=option)

        # Checked here, so every marker and comparison sees both documents.
        # `pytest.fail` gets past the callers that record an error as an outcome.
        if len(documents) != 2:
            pytest.fail(f"loads_all gave {len(documents)} documents, not 2")

        return documents

    encode = yamlrocks.dumps if function == DUMPS else yamlrocks.to_json
    return encode(value, option=option, default=fallback)


def data(result):
    """The plain data a load gave, whatever path produced it, with its types.

    The types count: `1`, `1.0` and `True` are equal in Python, but a path that
    gives one where another gives the other loads different data.
    """
    if isinstance(result, yamlrocks.YAMLRocksDocument):
        return shape(result.to_dict())

    if isinstance(result, list) and any(
        isinstance(item, yamlrocks.YAMLRocksDocument) for item in result
    ):
        return shape([item.to_dict() for item in result])

    return shape(plain(result))


def shape(value):
    """`value` with the type of every node in it, so a type change is visible."""
    if isinstance(value, yamlrocks.YAMLRocksDocument):
        before = shape(value.to_dict())
        value["edited"] = EDIT
        return ("YAMLRocksDocument", before, yamlrocks.dumps(value))

    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("YAMLRocksTag", value.tag, shape(value.value))

    if isinstance(value, dict):
        items = tuple((shape(key), shape(item)) for key, item in value.items())
        return (type(value).__name__, items)

    if isinstance(value, list | tuple):
        return (type(value).__name__, tuple(shape(item) for item in value))

    return (type(value).__name__, value)


def observe(function, option, config_dir, **inputs):
    """Everything a call shows: its result or error, with types, and its log."""
    with logged() as messages:
        # An error is an outcome here, compared like any result.
        try:
            outcome = ("returned", shape(call(function, option, config_dir, **inputs)))
        except Exception as error:
            outcome = ("raised", type(error).__name__, str(error))
    return outcome, tuple(messages)


def assert_returned(observation):
    """Fail with the error when an observed call raised."""
    (outcome, *_), _ = observation
    assert outcome == "returned", observation


def assert_path_shape(function, option, result):
    """The result has the shape of the path `option` selects, not plain data in disguise."""
    names = names_in(option)
    if function == LOADS_ALL:
        assert type(result) is list, result
        documents = result
    else:
        documents = [result]

    for document in documents:
        if "ROUND_TRIP" in names:
            assert type(document) is yamlrocks.YAMLRocksDocument, document
        else:
            wrong = misannotated(document, annotated="ANNOTATED" in names)
            assert wrong is None, (type(wrong), wrong)


def load_data(function, option, config_dir, **inputs):
    """The data a load gives under `option`, after checking its path's shape."""
    result = call(function, option, config_dir, **inputs)
    assert_path_shape(function, option, result)
    return data(result)


def same_reading(names):
    """The flags of a load without ROUND_TRIP that reads as `names` do.

    Upgrading reads as strict 1.1 does, and only a round-trip load upgrades.
    """
    if "UPGRADE_1_1" in names:
        return names - {"UPGRADE_1_1"} | {"YAML_1_1"}
    return names


def assert_same_data_on_every_path(function, option, config_dir):
    """The plain, annotated and round-trip loads agree on the data under `option`."""
    names = names_in(option)
    # ANNOTATE_NUMBERS rides along with the annotated path it modifies.
    path_names = PATH_FLAGS | {"ANNOTATE_NUMBERS"}
    data_names = names - path_names - WRITE_STYLE_ON_LOAD
    data_option = combine(same_reading(data_names))
    round_trip_names = data_names - NOT_FOR_ROUND_TRIP

    plain_data = load_data(function, data_option, config_dir)
    annotated_option = data_option | combine(
        {"ANNOTATED"} | names & {"ANNOTATE_NUMBERS"}
    )
    assert load_data(function, annotated_option, config_dir) == plain_data

    round_trip_data = load_data(
        function, combine(round_trip_names | {"ROUND_TRIP"}), config_dir
    )
    plain_reading = combine(same_reading(round_trip_names))
    assert round_trip_data == load_data(function, plain_reading, config_dir)

    # The call itself gives the data, and the shape, of the path it selects.
    expected = round_trip_data if "ROUND_TRIP" in names else plain_data
    assert load_data(function, option, config_dir) == expected


# -- The table --------------------------------------------------------------


def test_table_lists_every_exported_flag():
    """The spec names exactly the flags the library exports, so a new one fails here."""
    exported = {
        name.removeprefix("OPT_") for name in dir(yamlrocks) if name.startswith("OPT_")
    }
    assert exported == set(FLAGS)


def test_flags_are_34_single_bits_in_table_order():
    """The flags are 34 distinct single bits filling bits 0 to 33, in table order."""
    assert [bit(name) for name in FLAGS] == [1 << n for n in range(34)]


def test_table_names_only_known_functions():
    """Every role in the spec is a set of known functions, never empty."""
    for name, functions in FLAGS.items():
        assert functions, name
        assert functions <= set(FUNCTIONS), name


# -- Single flags -----------------------------------------------------------

INAPPLICABLE = [
    (function, name)
    for function in FUNCTIONS
    for name in FLAGS
    if function not in FLAGS[name]
]


@pytest.mark.parametrize(
    ("function", "name"),
    INAPPLICABLE,
    ids=[f"{function}:{name}" for function, name in INAPPLICABLE],
)
def test_inapplicable_flag(function, name, config_dir):
    """A flag that does not apply to a function raises, naming the functions it applies to."""
    takers = [f"{taker}()" for taker in FUNCTIONS if taker in FLAGS[name]]
    message = (
        f"{function}() does not take OPT_{name}: it only applies to "
        f"{listed(takers, 'and')}"
    )
    # The flags `loads_all` lacks only because it resolves no includes say so.
    if function == LOADS_ALL and FLAGS[name] == LOADS_ONLY:
        message += "; use loads() for include resolution"

    with pytest.raises(
        INAPPLICABLE_FLAG_ERROR, match=f"^{re.escape(message)}{MESSAGE_END}"
    ):
        call(function, bit(name), config_dir)


# For an applicable flag, the input and the other flags that let it show an
# effect, where the shared ones do not.
DUPLICATE_KEYS = "a: 1\na: 2\n"
COMPLEX_KEY = "? [a, b]\n: c\n"
NUMBERS = "count: 3\nratio: 0.5\n"
MISSING_SECRET = "secret: !secret nope\n"
MISSING_ENV = f"env: !env_var {MISSING_ENV_NAME}\n"


@dataclasses.dataclass(frozen=True)
class Witness:
    """Where a flag shows its effect: base flags, an input, and what raises."""

    base: frozenset[str] = frozenset()
    document: str = DOCUMENT
    # What the call raises with the flag set, when raising is its effect.
    raises: type[Exception] | None = None
    # What the call raises without the flag, when the flag turns that into a log.
    raises_without: type[Exception] | None = None


WITNESSES: dict[str, Witness] = {
    "YAML_1_1_WARN": Witness(base=frozenset({"YAML_1_1"})),
    "ANNOTATE_NUMBERS": Witness(base=frozenset({"ANNOTATED"}), document=NUMBERS),
    "UPGRADE_1_1": Witness(base=frozenset({"ROUND_TRIP"})),
    "INCLUDE_DIR_RECURSIVE": Witness(base=frozenset({"INCLUDES"})),
    "SECRET_NOT_FOUND_WARN": Witness(
        base=frozenset({"SECRETS"}),
        document=MISSING_SECRET,
        raises_without=yamlrocks.YAMLRocksSecretNotFoundError,
    ),
    "ENV_VAR_NOT_FOUND_WARN": Witness(
        base=frozenset({"ENV_VAR"}),
        document=MISSING_ENV,
        raises_without=yamlrocks.YAMLRocksEnvVarError,
    ),
    "DUPLICATE_KEYS_ERROR": Witness(
        document=DUPLICATE_KEYS, raises=yamlrocks.YAMLRocksDuplicateKeyError
    ),
    "DUPLICATE_KEYS_WARN": Witness(document=DUPLICATE_KEYS),
    "REJECT_COMPLEX_KEYS": Witness(
        document=COMPLEX_KEY, raises=yamlrocks.YAMLRocksComplexKeyError
    ),
}
# A load only stores a write style on a round-trip document.
LOAD_WITNESSES = {
    name: Witness(base=frozenset({"ROUND_TRIP"})) for name in WRITE_STYLE_ON_LOAD
}

APPLICABLE = [
    (function, name)
    for function in FUNCTIONS
    for name in FLAGS
    if function in FLAGS[name]
]


@pytest.mark.parametrize(
    ("function", "name"),
    APPLICABLE,
    ids=[f"{function}:{name}" for function, name in APPLICABLE],
)
def test_applicable_flag_has_an_effect(function, name, config_dir):
    """A flag the spec says a function reads changes what the call does, or names its default."""
    if (function, name) in NAMES_THE_DEFAULT:
        observed = observe(function, bit(name), config_dir)
        assert_returned(observed)
        assert observed == observe(function, 0, config_dir)
        assert marked(function, name, call(function, bit(name), config_dir))
        return

    if name == "SERIALIZE_NUMPY" and numpy is None:
        pytest.skip("numpy is not installed")

    if function in READ and name in LOAD_WITNESSES:
        witness = LOAD_WITNESSES[name]
    else:
        witness = WITNESSES.get(name, Witness())
    base = combine(witness.base)
    option = base | bit(name)

    if witness.raises_without:
        with pytest.raises(witness.raises_without):
            call(function, base, config_dir, document=witness.document)
    else:
        without = observe(function, base, config_dir, document=witness.document)
        assert_returned(without)

    if witness.raises:
        with pytest.raises(witness.raises):
            call(function, option, config_dir, document=witness.document)
        return

    observed = observe(function, option, config_dir, document=witness.document)
    assert_returned(observed)
    if witness.raises_without:
        # The warn flag turns the error into a log line.
        _, messages = observed
        assert messages
    else:
        assert observed != without


# For each writer flag, what its effect leaves in the output of the shared
# value, all of it, and that the output without the flag lacks. What a marker
# leaves to the dedicated tests says so.
DATETIME = rb"2024-01-15T13:30:45"
MARKERS: dict[str, Callable[[bytes], bool]] = {
    # Strict 1.1 quotes what a 1.1 reader takes for something else: a bare
    # `y`, a sexagesimal and a timestamp.
    "YAML_1_1": output_marker(
        rb"""letter: ["']y["']""",
        rb"""elapsed: ["']10:20""",
        rb"""stamp: ["']2024-01-15""",
    ),
    # PyYAML's variant quotes timestamps and sexagesimals but not a bare `y`.
    "PYYAML_COMPAT": output_marker(
        rb"""stamp: ["']2024-01-15""",
        rb"""elapsed: ["']10:20""",
        rb"letter: y[\n,}]",
    ),
    # The indent step, measured from a top-level key to its first child.
    "INDENT_2": output_marker(rb"(\A|\n)alpha:\n  \w"),
    "INDENT_4": output_marker(rb"(\A|\n)alpha:\n    \w"),
    "INDENTLESS_SEQUENCES": output_marker(rb"\n( *)nested:\n\1- 1"),
    # One flow mapping on one line, between the optional markers.
    "FLOW_STYLE": output_marker(rb"\A(---\n)?\{[^\n]*\}\n(\.\.\.\n)?\Z"),
    # Top level and nested keys both sorted.
    "SORT_KEYS": output_marker(rb"alpha.*flag.*letter.*nested.*zeta"),
    "EXPLICIT_START": output_marker(rb"\A---\n"),
    "EXPLICIT_END": output_marker(rb"\n\.\.\.\n\Z"),
    # Every quoted scalar single quoted, none double. The fallback to double
    # quotes for a line break is left to the dumping tests.
    "SINGLE_QUOTES": output_marker(
        rb"quoted: 'a: b'", rb"flag: 'yes'", absent=(rb'"',)
    ),
    # Every null, at the top and nested.
    "NULL_AS_KEYWORD": output_marker(rb"zeta: null", rb"three: null"),
    "NULL_AS_TILDE": output_marker(rb"zeta: ~", rb"three: ~"),
    # Arrays and scalars both, whole: both elements and nothing after them,
    # as a flow list (flow YAML, JSON) or a block sequence at any indent.
    "SERIALIZE_NUMPY": output_marker(
        rb'array"?:\s*(\[\s*1,\s*2\s*\]|\n( *)- 1\n\2- 2\n(?!\2- ))',
        rb'scalar"?:\s*5(?=[\s,}])',
    ),
    # Every datetime type goes to `default`.
    "PASSTHROUGH_DATETIME": output_marker(
        field(b"naive", b"fallback datetime"),
        field(b"aware", b"fallback datetime"),
        field(b"day", b"fallback date(?!time)"),
        field(b"clock", b"fallback time"),
    ),
    "PASSTHROUGH_DATACLASS": output_marker(field(b"point", b"fallback Point")),
    # From datetimes and times alike.
    "OMIT_MICROSECONDS": output_marker(
        field(b"naive", DATETIME + rb"(?![.\d])"),
        field(b"aware", DATETIME + rb"(?![.\d])"),
        field(b"clock", rb"13:30:45(?![.\d])"),
        absent=(rb"\.123456",),
    ),
    # A naive datetime only: a time gets no offset.
    "NAIVE_UTC": output_marker(
        field(b"naive", DATETIME + rb"(\.123456)?(\+00:00|Z)"),
        field(b"clock", rb"13:30:45(\.123456)?(?![\d.+Z])"),
    ),
    "UTC_Z": output_marker(field(b"aware", DATETIME + rb"(\.123456)?Z")),
}
# JSON indents its own way: the same step, measured on a quoted key.
JSON_MARKERS = {
    **MARKERS,
    "INDENT_2": output_marker(rb'\n  "alpha": \{\n    "\w'),
    "INDENT_4": output_marker(rb'\n    "alpha": \{\n        "\w'),
}


def marked(function, name, output):
    """Whether the effect of flag `name` shows in the output of `function`."""
    markers = JSON_MARKERS if function == TO_JSON else MARKERS
    return markers[name](output)


WRITER_FLAGS = [
    (function, name)
    for function, name in APPLICABLE
    if function in WRITE and not inert(function, name)
]


@pytest.mark.parametrize(
    ("function", "name"),
    WRITER_FLAGS,
    ids=[f"{function}:{name}" for function, name in WRITER_FLAGS],
)
def test_writer_flag_marker(function, name, config_dir):
    """Each writer flag leaves its marker in the output, which is absent without it."""
    if name == "SERIALIZE_NUMPY" and numpy is None:
        pytest.skip("numpy is not installed")

    assert marked(function, name, call(function, bit(name), config_dir))
    assert not marked(function, name, call(function, 0, config_dir))


@dataclasses.dataclass(frozen=True)
class Interaction:
    """How two writer flags combine, when it is not each adding its own effect."""

    # The flags whose marker shows in the output; the others are hidden.
    shows: frozenset[str]
    # The flag whose output alone the pair gives, when one flag wins outright.
    same_as: str | None = None
    # A regex the combined output also contains, for what neither gives alone.
    also: bytes | None = None


def wins(winner, *, shows=None):
    """One flag of the pair wins: the output is that flag's output alone."""
    return Interaction(shows=frozenset(shows or {winner}), same_as=winner)


def both(first, second, also):
    """Both effects show, combined in a way `also` pins."""
    return Interaction(shows=frozenset({first, second}), also=also)


# The datetime flags combine on the same timestamp, so the pair pins the result.
# PASSTHROUGH_DATETIME next to any of the other three is a conflict instead:
# it hands every date, time and datetime to `default` before they could format
# it.
DATETIME_INTERACTIONS = {
    frozenset({"NAIVE_UTC", "UTC_Z"}): both(
        "NAIVE_UTC", "UTC_Z", rb'naive"?:\s*"?2024-01-15T13:30:45\.123456Z'
    ),
    frozenset({"OMIT_MICROSECONDS", "UTC_Z"}): both(
        "OMIT_MICROSECONDS", "UTC_Z", rb'aware"?:\s*"?2024-01-15T13:30:45Z'
    ),
    frozenset({"OMIT_MICROSECONDS", "NAIVE_UTC"}): both(
        "OMIT_MICROSECONDS",
        "NAIVE_UTC",
        rb'naive"?:\s*"?2024-01-15T13:30:45\+00:00',
    ),
}

# Writer pairs that interact, per function. Every other pair of writer flags
# must show both markers and differ from each flag alone, so dropping either
# flag fails.
WRITER_INTERACTIONS: dict[tuple[str, frozenset[str]], Interaction] = {
    **{(DUMPS, pair): result for pair, result in DATETIME_INTERACTIONS.items()},
    **{(TO_JSON, pair): result for pair, result in DATETIME_INTERACTIONS.items()},
    (DUMPS, frozenset({"SINGLE_QUOTES", "YAML_1_1"})): both(
        "SINGLE_QUOTES", "YAML_1_1", rb"letter: 'y'"
    ),
    (DUMPS, frozenset({"SINGLE_QUOTES", "PYYAML_COMPAT"})): both(
        "SINGLE_QUOTES", "PYYAML_COMPAT", rb"stamp: '2024-01-15'"
    ),
    # Flow style has no block layout to indent, and always writes a null as
    # `null`. Both pairs stay allowed: the indent still sets the continuation
    # indent of a wrapped flow collection (so its "wins" holds only unwrapped,
    # and test_indent_sets_the_wrapped_flow_continuation pins the rest), and
    # NULL_AS_KEYWORD names what flow style writes anyway. That one holds for
    # any value and any `width=`.
    (DUMPS, frozenset({"FLOW_STYLE", "INDENT_4"})): wins("FLOW_STYLE"),
    (DUMPS, frozenset({"FLOW_STYLE", "NULL_AS_KEYWORD"})): wins(
        "FLOW_STYLE", shows={"FLOW_STYLE", "NULL_AS_KEYWORD"}
    ),
    (DUMPS, frozenset({"INDENT_4", "INDENTLESS_SEQUENCES"})): both(
        "INDENT_4", "INDENTLESS_SEQUENCES", rb"\n    nested:\n    - 1"
    ),
}


def test_writer_interactions_name_acting_pairs():
    """Each pinned writer interaction is a pair of flags that both act on its function."""
    for function, pair in WRITER_INTERACTIONS:
        assert len(pair) == 2, pair
        assert all(not inert(function, name) for name in pair), (function, pair)
        assert broken_rule(function, pair) is None, (function, pair)


def assert_writer_pair(function, first, second, config_dir):
    """The output of a writer pair shows what each flag does, or the pinned interaction."""
    output = call(function, bit(first) | bit(second), config_dir)
    interaction = WRITER_INTERACTIONS.get((function, frozenset({first, second})))
    shows = interaction.shows if interaction else {first, second}
    for name in (first, second):
        assert marked(function, name, output) == (name in shows), (name, output)

    if interaction is None:
        # Each flag adds something the other alone does not give.
        for name in (first, second):
            assert output != call(function, bit(name), config_dir), name
        return

    if interaction.same_as:
        assert output == call(function, bit(interaction.same_as), config_dir)

    if interaction.also:
        assert re.search(interaction.also, output, re.DOTALL), output


# The writer pairs whose winner depends on `width=`: only for unwrapped output.
WIDTH_DEPENDENT = frozenset({(DUMPS, frozenset({"FLOW_STYLE", "INDENT_4"}))})
WRAPPED_WINS = [
    (pair, interaction.same_as)
    for (function, pair), interaction in WRITER_INTERACTIONS.items()
    if function == DUMPS
    and interaction.same_as
    and (function, pair) not in WIDTH_DEPENDENT
]
# Narrow enough that the shared value wraps in flow style and folds in block.
WRAP_WIDTH = 20


@pytest.mark.parametrize(
    ("pair", "winner"),
    WRAPPED_WINS,
    ids=["|".join(sorted(pair)) for pair, _ in WRAPPED_WINS],
)
def test_dumps_winner_holds_when_wrapped(pair, winner):
    """A `dumps` pair where one flag wins gives the winner's output at a narrow width too."""
    output = yamlrocks.dumps(
        VALUE, option=combine(pair), default=fallback, width=WRAP_WIDTH
    )
    alone = yamlrocks.dumps(
        VALUE, option=bit(winner), default=fallback, width=WRAP_WIDTH
    )
    assert output == alone


def test_width_dependent_pairs_name_pinned_interactions():
    """Each width-dependent pair is a pinned writer interaction."""
    assert WIDTH_DEPENDENT.issubset(WRITER_INTERACTIONS)


# A flow mapping too wide for WRAP_WIDTH, with plain scalars only, so the
# breaks fall between entries and nothing gets folded.
WRAPPING = {"numbers": list(range(12)), "nothing": None}


@pytest.mark.parametrize(
    ("indent", "step"), [(None, 2), ("INDENT_2", 2), ("INDENT_4", 4)]
)
def test_indent_sets_the_wrapped_flow_continuation(indent, step):
    """Under flow style, the indent flag sets the indent of wrapped continuation lines."""
    option = bit("FLOW_STYLE") | (bit(indent) if indent else 0)
    output = yamlrocks.dumps(WRAPPING, option=option, width=WRAP_WIDTH)

    first, *continued = output.decode().splitlines()
    assert first.startswith("{numbers: [0, 1,"), output
    assert continued, output
    for line in continued:
        assert line.startswith(" " * step) and line[step] != " ", output
    assert yamlrocks.loads(output) == WRAPPING


# -- Load markers -----------------------------------------------------------


class Document(NamedTuple):
    """One loaded document as a marker sees it."""

    raw: object
    values: object
    # A round-trip document written after an edit, to show stored write styles.
    written: bytes


@dataclasses.dataclass
class Loaded:
    """What a load showed: every document, the log, any error."""

    documents: list[Document] = dataclasses.field(default_factory=list)
    messages: tuple[str, ...] = ()
    error: Exception | None = None


def load(function, option, config_dir, document, second=None):
    """Load under `option` and keep everything a marker looks at."""
    with logged() as messages:
        try:
            result = call(
                function, option, config_dir, document=document, second=second
            )
        except Exception as error:  # A marker can be the error itself.
            return Loaded(messages=tuple(messages), error=error)

    documents = []
    for raw in result if function == LOADS_ALL else [result]:
        if isinstance(raw, yamlrocks.YAMLRocksDocument):
            values = plain(raw.to_dict())
            raw["edited"] = EDIT
            documents.append(Document(raw, values, yamlrocks.dumps(raw)))
        else:
            documents.append(Document(raw, plain(raw), b""))
    return Loaded(documents, tuple(messages))


def has_values(**expected):
    """A check that the document loaded these values, types included."""

    def check(document):
        values = document.values
        if not isinstance(values, dict):
            return False
        return all(
            key in values and values[key] == value and type(values[key]) is type(value)
            for key, value in expected.items()
        )

    return check


def writes(*patterns):
    """A check that the edited round-trip document writes every pattern."""
    return lambda document: all(re.search(p, document.written) for p in patterns)


def all_of(*checks):
    """A check that passes when every one of `checks` does."""
    return lambda document: all(check(document) for check in checks)


def annotated_throughout(document):
    """Whether every mapping, sequence, string and key loaded annotated."""
    raw = document.raw
    if type(raw) is not yamlrocks.YAMLRocksAnnotatedDict:
        return False
    return misannotated(raw, annotated=True) is None


def annotated_numbers(document):
    """Whether the int and the float loaded annotated, and the null stayed None."""
    try:
        numbers = document.raw["nested"]["list"]
        integer, real = numbers[0], numbers[2]["three"]
        nothing = document.raw["nothing"]
    except (KeyError, IndexError, TypeError):
        return False
    return (
        type(integer) is yamlrocks.YAMLRocksAnnotatedInt
        and type(real) is yamlrocks.YAMLRocksAnnotatedFloat
        and nothing is None
    )


def upgraded(document):
    """Whether a round-trip document writes its 1.1 values as canonical 1.2."""
    if not isinstance(document.raw, yamlrocks.YAMLRocksDocument):
        return False
    return document.written.startswith(b"%YAML 1.2\n---\n") and all(
        line in document.written
        for line in (
            b"\nenabled: true\n",
            b"\nletter: true\n",
            b"\nmask: 511\n",
            b"\nelapsed: 90\n",
        )
    )


@dataclasses.dataclass(frozen=True)
class LoadMarker:
    """How a read flag shows on every document of a load of the shared document."""

    # What the flag shows on each document of a load that returned.
    check: Callable[[Document], bool] | None = None
    # Texts the log has once per document, for a flag that logs.
    logs: tuple[str, ...] = ()
    # Or, for a flag whose effect is an error, the error it raises.
    error: type[Exception] | None = None
    # A snippet the shared document needs for the flag to have anything to do.
    snippet: str = ""
    # Flags of which one must be set for this one to act; the first is the one
    # the marker test sets.
    needs: tuple[str, ...] = ()


ONE_ONE_VALUES = {"enabled": True, "mask": 511, "elapsed": 90}
DATE = dt.date(2024, 1, 15)
AWARE = dt.datetime(2024, 1, 15, 13, 30, 45, tzinfo=dt.UTC)
SCHEMA_FLAGS = ("YAML_1_1", "PYYAML_COMPAT", "UPGRADE_1_1")
DUPLICATE_SNIPPET = "dup: 1\ndup: 2\n"
LOAD_MARKERS: dict[str, LoadMarker] = {
    # Strict 1.1: `yes`, a bare `y`, octal and sexagesimal. Timestamps stay
    # strings, as the schema interaction cases pin. A document's own `%YAML`
    # directive winning over the flag is left to the version tests.
    "YAML_1_1": LoadMarker(has_values(letter=True, **ONE_ONE_VALUES)),
    # Reads as strict 1.1, and the round-trip document writes canonical 1.2.
    "UPGRADE_1_1": LoadMarker(
        all_of(has_values(letter=True, **ONE_ONE_VALUES), upgraded),
        needs=("ROUND_TRIP",),
    ),
    # PyYAML's variant: 1.1, but a bare `y` stays a string, and timestamps
    # resolve. Rejecting a multi-document stream in `loads` and accepting
    # unindented flow content are left to the compat tests.
    "PYYAML_COMPAT": LoadMarker(
        has_values(letter="y", when=DATE, at=AWARE, **ONE_ONE_VALUES)
    ),
    # Every scalar the two schemas type differently, once per document.
    "YAML_1_1_WARN": LoadMarker(
        logs=("syntax 'yes'", "syntax '0777'", "syntax '1:30'"), needs=SCHEMA_FLAGS
    ),
    # Byte for byte fidelity of the source is left to the compliance suite.
    "ROUND_TRIP": LoadMarker(
        lambda document: type(document.raw) is yamlrocks.YAMLRocksDocument
    ),
    # Locations themselves are left to the annotated tests.
    "ANNOTATED": LoadMarker(annotated_throughout),
    "ANNOTATE_NUMBERS": LoadMarker(annotated_numbers, needs=("ANNOTATED",)),
    "INCLUDES": LoadMarker(
        all_of(
            has_values(part={"from": "part"}),
            lambda document: (
                document.values["items"] == ["top"]
                or document.values["items"] == ["top", "deep"]
            ),
        )
    ),
    "INCLUDE_DIR_RECURSIVE": LoadMarker(
        lambda document: sorted(document.values.get("items") or ()) == ["deep", "top"],
        needs=("INCLUDES",),
    ),
    "SECRETS": LoadMarker(has_values(secret="hunter2")),
    # A variable that is set, and one that is not but has a default.
    "ENV_VAR": LoadMarker(
        has_values(env="from the environment", with_default="fallback")
    ),
    # The miss is logged once and resolves to None.
    "SECRET_NOT_FOUND_WARN": LoadMarker(
        has_values(lost=None),
        logs=("'nope'",),
        snippet="lost: !secret nope\n",
        needs=("SECRETS",),
    ),
    # Logged once per miss: the variable with a default is no miss.
    "ENV_VAR_NOT_FOUND_WARN": LoadMarker(
        has_values(unset=None),
        logs=(MISSING_ENV_NAME,),
        snippet=f"unset: !env_var {MISSING_ENV_NAME}\n",
        needs=("ENV_VAR",),
    ),
    "PASSTHROUGH_TAG": LoadMarker(has_values(tagged=("tag", "!custom", "thing"))),
    # The merge key exemption is left to the duplicate key tests.
    "DUPLICATE_KEYS_ERROR": LoadMarker(
        error=yamlrocks.YAMLRocksDuplicateKeyError, snippet=DUPLICATE_SNIPPET
    ),
    # Logged once, and the last value kept.
    "DUPLICATE_KEYS_WARN": LoadMarker(
        has_values(dup=2),
        logs=("duplicate mapping key 'dup'",),
        snippet=DUPLICATE_SNIPPET,
    ),
    "REJECT_COMPLEX_KEYS": LoadMarker(
        error=yamlrocks.YAMLRocksComplexKeyError, snippet=COMPLEX_KEY
    ),
    # A date and an aware datetime, while a quoted timestamp stays a string.
    "TIMESTAMPS": LoadMarker(has_values(when=DATE, at=AWARE, quoted_day="2024-01-15")),
    # A load stores a write style for what an edit adds, and leaves what the
    # source already had as it was.
    "SINGLE_QUOTES": LoadMarker(
        writes(rb"quoted: 'a: b'", rb'\nquoted: "a: b"\n'), needs=("ROUND_TRIP",)
    ),
    "NULL_AS_KEYWORD": LoadMarker(
        writes(rb"edited:\n  nothing: null", rb"\nblank:\n"), needs=("ROUND_TRIP",)
    ),
    "NULL_AS_TILDE": LoadMarker(
        writes(rb"edited:\n  nothing: ~", rb"\nnothing: null\n", rb"\nblank:\n"),
        needs=("ROUND_TRIP",),
    ),
}


def shows(name, loaded):
    """Whether the marker of read flag `name` shows on every document of `loaded`."""
    marker = LOAD_MARKERS[name]
    if marker.error:
        return isinstance(loaded.error, marker.error)

    if loaded.error is not None or not loaded.documents:
        return False

    if marker.check and not all(marker.check(d) for d in loaded.documents):
        return False

    count = len(loaded.documents)
    return all(
        sum(text in message for message in loaded.messages) == count
        for text in marker.logs
    )


def acts(function, name, names):
    """Whether flag `name` acts on `function` next to the flags in `names`."""
    if inert(function, name):
        return False

    if function in WRITE:
        return True

    needs = LOAD_MARKERS[name].needs
    return not needs or bool(names & set(needs))


def document_for(names):
    """The shared document with the snippets the flags in `names` need."""
    return DOCUMENT + "".join(LOAD_MARKERS[name].snippet for name in sorted(names))


def trigger(function, name):
    """The input on which flag `name` shows on `function`."""
    if function in READ and not inert(function, name):
        return {"document": document_for({name})}
    # The shared value already gives every writer flag something to do.
    return {}


READ_FLAGS = [(function, name) for function, name in APPLICABLE if function in READ]


def test_load_markers_cover_every_read_flag():
    """Every flag a load reads has a marker that checks something."""
    assert {name for _, name in READ_FLAGS} == set(LOAD_MARKERS)
    for name, marker in LOAD_MARKERS.items():
        assert marker.check or marker.logs or marker.error, name


@pytest.mark.parametrize(
    ("function", "name"),
    READ_FLAGS,
    ids=[f"{function}:{name}" for function, name in READ_FLAGS],
)
def test_read_flag_marker(function, name, config_dir):
    """Each read flag shows its marker on every document, and a load without it does not."""
    needs = LOAD_MARKERS[name].needs
    base = frozenset(needs[:1])
    document = document_for({name})
    assert shows(name, load(function, combine(base | {name}), config_dir, document))
    assert not shows(name, load(function, combine(base), config_dir, document))


ERROR_FLAGS = [name for name, marker in LOAD_MARKERS.items() if marker.error]


@pytest.mark.parametrize("path", list(LOAD_PATHS))
@pytest.mark.parametrize("name", ERROR_FLAGS)
def test_loads_all_error_flag_reaches_the_second_document(name, path, config_dir):
    """An error flag raises on a stream whose first document is clean and second is not."""
    option = combine({name} | LOAD_PATHS[path])
    loaded = load(LOADS_ALL, option, config_dir, DOCUMENT, document_for({name}))
    # A round-trip load refuses REJECT_COMPLEX_KEYS before reading anything.
    error = expected_error(LOADS_ALL, option)
    if error:
        assert isinstance(loaded.error, error), loaded.error
        return

    assert shows(name, loaded), loaded.error


# Read pairs that interact: the flags whose marker shows, when that is not both.
# Upgrading under PyYAML's variant of 1.1 interacts too, but takes a third
# flag (ROUND_TRIP), so test_upgrade_under_pyyaml_compat_writes_its_reading
# pins it.
LOAD_INTERACTIONS: dict[frozenset[str], frozenset[str]] = {}
# Read pairs where both markers show but cannot tell the flags apart, so
# dropping one of them goes unseen by markers. PyYAML's variant resolves
# timestamps by itself.
OVERLAPPING_LOAD_PAIRS = frozenset({frozenset({"PYYAML_COMPAT", "TIMESTAMPS"})})


def test_load_interactions_name_acting_pairs():
    """Each pinned read interaction is a pair of flags that both act on a load."""
    for pair in LOAD_INTERACTIONS.keys() | OVERLAPPING_LOAD_PAIRS:
        assert len(pair) == 2, pair
        assert all(acts(LOADS, name, pair) for name in pair), pair
        assert broken_rule(LOADS, pair) is None, pair


@pytest.mark.parametrize("function", [LOADS, LOADS_ALL])
def test_upgrade_under_pyyaml_compat_writes_its_reading(function, config_dir):
    """Upgrading a round-trip document read with PyYAML's schema writes what that schema read."""
    option = combine({"UPGRADE_1_1", "PYYAML_COMPAT", "ROUND_TRIP"})
    loaded = load(function, option, config_dir, DOCUMENT)
    assert loaded.error is None, loaded.error

    for document in loaded.documents:
        assert has_values(letter="y", when=DATE, at=AWARE, **ONE_ONE_VALUES)(document)

        # The bare `y` PyYAML's schema kept a string stays as written.
        written = document.written
        assert written.startswith(b"%YAML 1.2\n---\n"), written
        for line in (
            b"\nenabled: true\n",
            b"\nletter: y\n",
            b"\nmask: 511\n",
            b"\nelapsed: 90\n",
            b"\nwhen: 2024-01-15\n",
            b"\nat: 2024-01-15T13:30:45Z\n",
        ):
            assert line in written, (line, written)

        # Pinned as found: the timestamps stay plain, which a 1.2 reader
        # without timestamps reads back as strings, not the date it was.
        assert yamlrocks.loads(written)["when"] == "2024-01-15"


def assert_load_pair(function, first, second, config_dir):
    """A load under a pair of acting read flags shows what each does, or the pinned interaction."""
    names = frozenset({first, second})
    option = combine(names)

    if names in LOAD_INTERACTIONS:
        loaded = load(function, option, config_dir, document_for(names))
        for name in names:
            assert shows(name, loaded) == (name in LOAD_INTERACTIONS[names]), name
        return

    # An error hides every other marker, so each error flag gets a load with
    # its own trigger, and the other flags a load without any.
    errors = {name for name in names if LOAD_MARKERS[name].error}
    quiet = names - errors
    for name in errors:
        loaded = load(function, option, config_dir, document_for(quiet | {name}))
        assert shows(name, loaded), (name, loaded)

    loaded = load(function, option, config_dir, document_for(quiet))
    for name in quiet:
        assert shows(name, loaded), (name, loaded)


# -- Pairs ------------------------------------------------------------------

PAIRS = [
    (function, first, second)
    for function in FUNCTIONS
    for first, second in itertools.combinations(FLAGS, 2)
]


@pytest.mark.parametrize(
    ("function", "first", "second"),
    PAIRS,
    ids=[f"{function}:{first}|{second}" for function, first, second in PAIRS],
)
def test_flag_pair(function, first, second, config_dir):
    """Every pair of flags does what the spec says, and loads the same data on every path."""
    option = bit(first) | bit(second)
    error = expected_error(function, option)
    if error:
        with pytest.raises(error, match=rule_pattern(function, option)):
            call(function, option, config_dir)
        return

    assert_returned(observe(function, option, config_dir))
    names = frozenset({first, second})

    # A flag that does nothing here and still passes the rules (it names the
    # default, or warns about a schema that is not picked) leaves the call
    # exactly as the other flag alone has it, also on the input that makes the
    # other flag act: same data, same log, same error.
    for name, other in ((first, second), (second, first)):
        if not acts(function, name, names):
            inputs = trigger(function, other)
            expected = observe(function, bit(other), config_dir, **inputs)
            assert observe(function, option, config_dir, **inputs) == expected, name

    if function in READ:
        assert_same_data_on_every_path(function, option, config_dir)

    if not all(acts(function, name, names) for name in names):
        return

    if function in READ:
        assert_load_pair(function, first, second, config_dir)
    elif numpy is not None or "SERIALIZE_NUMPY" not in names:
        assert_writer_pair(function, first, second, config_dir)


@pytest.mark.parametrize(
    ("function", "combination", "message"),
    RAISING_COMBINATIONS,
    ids=[
        f"{function}:{'|'.join(sorted(c))}" for function, c, _ in RAISING_COMBINATIONS
    ],
)
def test_raising_combination(function, combination, message, config_dir):
    """Each combination that breaks a rule raises with its exact message."""
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=f"^{re.escape(message)}{MESSAGE_END}"
    ):
        call(function, combine(combination), config_dir)


def test_raising_combinations_cover_every_rule_but_the_first():
    """The listed combinations break exactly the rule their message is for."""
    rules = {
        broken_rule(function, names) for function, names, _ in RAISING_COMBINATIONS
    }
    assert rules == set(RULES) - {"inapplicable"}


# -- Load interactions ------------------------------------------------------

# The flags that read a document as YAML 1.1, and none for the 1.2 default.
SCHEMAS = (None, "YAML_1_1", "PYYAML_COMPAT", "UPGRADE_1_1")

# `yes` and `true` are the same key only once `yes` is a boolean.
COLLIDING_KEYS = "yes: 1\ntrue: 2\n"
ONE_ONE_SYNTAX = "a: yes\nb: 0777\n"
TIMESTAMP_AND_LETTER = "d: 2024-01-15\nletter: y\n"


@dataclasses.dataclass(frozen=True)
class Expected:
    """What a load gives: its data, the warnings it logs, or what it raises."""

    data: object = None
    # A text each logged warning contains, one per warning, in order.
    warnings: tuple[str, ...] = ()
    raises: type[Exception] | None = None


def load_cases():
    """Each schema flag with the read flags whose effect depends on the schema."""
    for schema in SCHEMAS:
        names = frozenset({schema} if schema else ())
        label = schema or "1.2"
        one_one = schema is not None
        # PYYAML_COMPAT keeps a bare `y` a string; strict 1.1 makes it a boolean.
        letter = schema in ("YAML_1_1", "UPGRADE_1_1")

        if one_one:
            warned = Expected(data={True: 2}, warnings=("duplicate mapping key",))
            rejected = Expected(raises=yamlrocks.YAMLRocksDuplicateKeyError)
        else:
            warned = rejected = Expected(data={"yes": 1, True: 2})
        yield label, names | {"DUPLICATE_KEYS_WARN"}, COLLIDING_KEYS, warned
        yield label, names | {"DUPLICATE_KEYS_ERROR"}, COLLIDING_KEYS, rejected

        if one_one:
            diverging = Expected(
                data={"a": True, "b": 511}, warnings=("'yes'", "'0777'")
            )
        else:
            # 1.2 reads a leading zero integer as a string, not as octal.
            diverging = Expected(data={"a": "yes", "b": "0777"})
        yield label, names | {"YAML_1_1_WARN"}, ONE_ONE_SYNTAX, diverging

        dated = {"d": dt.date(2024, 1, 15), "letter": True if letter else "y"}
        yield label, names | {"TIMESTAMPS"}, TIMESTAMP_AND_LETTER, Expected(data=dated)


# Upgrading takes a round-trip load, so its cases run on that path alone.
LOAD_CASES = [
    (function, path, names, document, expected)
    for function in (LOADS, LOADS_ALL)
    for path in LOAD_PATHS
    for _, names, document, expected in load_cases()
    if broken_rule(function, names | LOAD_PATHS[path]) is None
]


@pytest.mark.parametrize(
    ("function", "path", "names", "document", "expected"),
    LOAD_CASES,
    ids=[
        f"{function}:{path}:{'|'.join(n for n in FLAGS if n in names)}"
        for function, path, names, *_ in LOAD_CASES
    ],
)
def test_schema_interaction_on_every_path(
    function, path, names, document, expected, config_dir
):
    """Schema flags combined with duplicate keys, 1.1 warnings and timestamps load alike on every path."""
    option = combine(names | LOAD_PATHS[path])

    def load(option):
        """The data of every document and the warnings logged loading them."""
        with logged() as messages:
            result = call(function, option, config_dir, document=document)
        assert_path_shape(function, option, result)
        documents = result if function == LOADS_ALL else [result]
        return [data(d) for d in documents], tuple(messages)

    if expected.raises:
        with logged() as messages, pytest.raises(expected.raises):
            call(function, option, config_dir, document=document)
        assert not messages
        return

    # `loads_all` reads the document twice, and both must load alike.
    count = 2 if function == LOADS_ALL else 1
    loaded, messages = load(option)
    assert loaded == [shape(expected.data)] * count
    warnings = expected.warnings * count
    assert len(messages) == len(warnings), messages
    for message, text in zip(messages, warnings, strict=True):
        assert text in message, messages

    # The warnings read the same on every path, positions included.
    assert messages == load(combine(same_reading(names)))[1]


# -- The rules, one at a time -----------------------------------------------


@pytest.mark.parametrize(
    ("first", "second", "expected"),
    [
        # Every inapplicable flag is named, each with where it does apply.
        (
            LOADS,
            {"SORT_KEYS", "FLOW_STYLE"},
            "loads() does not take OPT_FLOW_STYLE or OPT_SORT_KEYS: OPT_FLOW_STYLE "
            "only applies to dumps(); OPT_SORT_KEYS only applies to dumps() and "
            "to_json()",
        ),
        (
            LOADS_ALL,
            {"INCLUDES", "SECRETS"},
            "loads_all() does not take OPT_INCLUDES or OPT_SECRETS: OPT_INCLUDES "
            "only applies to loads(); OPT_SECRETS only applies to loads(); use "
            "loads() for include resolution",
        ),
        # Every conflicting pair is named.
        (
            LOADS,
            {"ROUND_TRIP", "ANNOTATED", "DUPLICATE_KEYS_ERROR", "DUPLICATE_KEYS_WARN"},
            CONFLICTS[frozenset({"ROUND_TRIP", "ANNOTATED"})]
            + "; "
            + CONFLICTS[frozenset({"DUPLICATE_KEYS_ERROR", "DUPLICATE_KEYS_WARN"})],
        ),
        # Every orphan is named.
        (
            LOADS,
            {"SECRET_NOT_FOUND_WARN", "ENV_VAR_NOT_FOUND_WARN"},
            "OPT_SECRET_NOT_FOUND_WARN needs OPT_SECRETS; "
            "OPT_ENV_VAR_NOT_FOUND_WARN needs OPT_ENV_VAR",
        ),
        # Every flag a mode leaves with nothing to do is named.
        (
            LOADS,
            {"ROUND_TRIP", "PASSTHROUGH_TAG", "REJECT_COMPLEX_KEYS"},
            "OPT_PASSTHROUGH_TAG and OPT_REJECT_COMPLEX_KEYS do not apply with "
            "OPT_ROUND_TRIP: a round-trip document keeps tags and keys as written",
        ),
        (
            LOADS_ALL,
            {"SINGLE_QUOTES", "NULL_AS_TILDE"},
            "OPT_SINGLE_QUOTES and OPT_NULL_AS_TILDE only apply to a load with "
            "OPT_ROUND_TRIP, where they set how edits are written",
        ),
    ],
    ids=[
        "inapplicable",
        "inapplicable-includes",
        "conflicts",
        "orphans",
        "round-trip",
        "write-styles",
    ],
)
def test_message_names_every_offender(first, second, expected, config_dir):
    """A message names every flag that breaks the rule, not only the first."""
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=f"^{re.escape(expected)}{MESSAGE_END}"
    ):
        call(first, combine(second), config_dir)


@pytest.mark.parametrize(
    ("function", "names", "rule"),
    [
        # Inapplicable before a conflict: neither indent flag is for loads.
        (LOADS, {"INDENT_2", "INDENT_4"}, "inapplicable"),
        # A conflict before an orphan.
        (LOADS, {"ROUND_TRIP", "ANNOTATED", "INCLUDE_DIR_RECURSIVE"}, "conflict"),
        # An orphan before a mode rule.
        (LOADS, {"ROUND_TRIP", "ANNOTATE_NUMBERS", "PASSTHROUGH_TAG"}, "orphan"),
        # A conflict before a mode rule, though only round trip makes one.
        (LOADS, {"NULL_AS_KEYWORD", "NULL_AS_TILDE"}, "conflict"),
    ],
    ids=[
        "inapplicable-first",
        "conflict-before-orphan",
        "orphan-before-mode",
        "conflict-before-mode",
    ],
)
def test_rules_are_checked_in_order(function, names, rule, config_dir):
    """A call breaking several rules raises for the first one, in a fixed order."""
    option = combine(names)
    assert broken_rule(function, names) == rule

    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=rule_pattern(function, option)
    ):
        call(function, option, config_dir)


@pytest.mark.parametrize("function", FUNCTIONS)
def test_unknown_bits_are_checked_before_the_rules(function, config_dir):
    """An unknown bit raises its own error, whatever rule the known flags break."""
    option = 1 << 63 | combine({"INDENT_2", "INDENT_4", "ROUND_TRIP"})
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=unknown_bits_message(option)
    ):
        call(function, option, config_dir)


@pytest.mark.parametrize(
    "names",
    [frozenset({name}) for name in FLAGS]
    + [frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE"})],
    ids=[*FLAGS, "NULL_AS_KEYWORD|NULL_AS_TILDE"],
)
@pytest.mark.parametrize("edited", [False, True], ids=["unmodified", "edited"])
def test_dumps_of_round_trip_document_rejects_every_flag(edited, names, config_dir):
    """`dumps` writes a round-trip document from its own layout, so any flag raises."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    # An unmodified document is written from its cached source; an edited one
    # goes through the emitter. Neither takes a flag.
    if edited:
        document["edited"] = EDIT
        document["quoted"] = "c: d"
    expected = yamlrocks.dumps(document)

    option = combine(names)
    # The rules of `dumps` itself come first; a flag that passes them still
    # has nothing to do on a document.
    if broken_rule(DUMPS, names):
        pattern = rule_pattern(DUMPS, option)
    else:
        flags = listed([f"OPT_{name}" for name in FLAGS if name in names], "or")
        pattern = re.escape(
            f"dumps() does not take {flags} for a YAMLRocksDocument: it writes "
            "the document's own layout"
        )
        pattern = f"^{pattern}{MESSAGE_END}"

    with pytest.raises(yamlrocks.YAMLRocksOptionError, match=pattern):
        yamlrocks.dumps(document, option=option)

    assert yamlrocks.dumps(document, option=0) == expected
    assert yamlrocks.dumps(document, option=None) == expected


# Each emit argument `dumps` takes besides `option`, with a value for it.
EMIT_ARGUMENTS = {
    "width": 20,
    "serializers": {Point: lambda point: [point.x, point.y]},
    "default": fallback,
    "represent": lambda value: None,
}


def document_message(function, names):
    """The exact message for emit arguments given next to a round-trip document."""
    return (
        f"^{re.escape(function)} does not take {listed(names, 'or')} for a "
        "YAMLRocksDocument: "
        f"it writes the document's own layout{MESSAGE_END}"
    )


@pytest.mark.parametrize(
    "names",
    [[name] for name in EMIT_ARGUMENTS] + [list(EMIT_ARGUMENTS)],
    ids=[*EMIT_ARGUMENTS, "all"],
)
def test_dumps_of_round_trip_document_rejects_emit_arguments(names):
    """Any emit argument next to a round-trip document is a TypeError naming each one."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    arguments = {name: EMIT_ARGUMENTS[name] for name in names}

    with pytest.raises(TypeError, match=document_message("dumps()", names)):
        yamlrocks.dumps(document, **arguments)


def test_dumps_of_round_trip_document_reports_a_flag_before_an_argument():
    """With a flag and an emit argument both given, the flag's option error wins."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(yamlrocks.YAMLRocksOptionError):
        yamlrocks.dumps(document, option=yamlrocks.OPT_SORT_KEYS, width=20)


@pytest.mark.parametrize(
    "arguments",
    [{"option": yamlrocks.OPT_SORT_KEYS}, {"width": 20}],
    ids=["flag", "argument"],
)
def test_dump_of_round_trip_document_to_a_target_goes_through_dumps(arguments):
    """`dump(doc, target)` raises as `dumps(doc)` does, and writes nothing."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    target = io.BytesIO()
    with pytest.raises(
        (yamlrocks.YAMLRocksOptionError, TypeError), match=r"^dumps\(\)"
    ):
        yamlrocks.dump(document, target, **arguments)
    assert target.getvalue() == b""


def test_dump_without_a_target_checks_the_option_first():
    """`dump(obj)` of anything but a document checks the option before it asks for a target."""
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=r"^dumps\(\) does not take"
    ):
        yamlrocks.dump({"a": 1}, option=yamlrocks.OPT_ROUND_TRIP)
    with pytest.raises(TypeError, match="requires a target"):
        yamlrocks.dump({"a": 1})


def test_check_option_names_a_function_it_knows():
    """The wrappers' option check refuses a function name it does not know."""
    with pytest.raises(ValueError, match="unknown function"):
        yamlrocks._check_option(0, "dump")


# -- Values that are not a set of known flags -------------------------------

# Every bit an exported flag uses, and the ones none does, derived from the
# module itself so a new flag needs no edit here.
EXPORTED_BITS = functools.reduce(
    operator.or_,
    (getattr(yamlrocks, name) for name in dir(yamlrocks) if name.startswith("OPT_")),
    0,
)
UNUSED_BITS = [position for position in range(64) if not EXPORTED_BITS >> position & 1]
# Per function, a known flag that changes the result, to set next to an
# unknown bit.
KNOWN_FLAG = {
    LOADS: "YAML_1_1",
    LOADS_ALL: "YAML_1_1",
    DUMPS: "SORT_KEYS",
    TO_JSON: "INDENT_4",
}


# The end of a message: pytest matches against the notes too, and PyO3 notes
# which argument it was processing.
MESSAGE_END = r"(\n|$)"


def unknown_bits_message(option):
    """The exact message for an option with bits no flag uses."""
    unknown = option & ~EXPORTED_BITS
    return (
        f"^option {option:#x} sets bits no OPT_\\* flag uses: {unknown:#x}{MESSAGE_END}"
    )


def test_unused_bits_are_the_ones_no_flag_uses():
    """The unused bits are exactly the 64-bit positions the spec gives no flag."""
    assert combine(FLAGS) == EXPORTED_BITS
    assert UNUSED_BITS
    assert all(not EXPORTED_BITS & 1 << position for position in UNUSED_BITS)


@pytest.mark.parametrize("position", UNUSED_BITS, ids=lambda n: f"bit_{n}")
@pytest.mark.parametrize("function", FUNCTIONS)
def test_unknown_bit_raises(function, position, config_dir):
    """A bit no flag uses raises, alone and next to a known flag, naming that bit."""
    unknown = 1 << position
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=unknown_bits_message(unknown)
    ):
        call(function, unknown, config_dir)

    option = unknown | bit(KNOWN_FLAG[function])
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=unknown_bits_message(option)
    ):
        call(function, option, config_dir)


@pytest.mark.parametrize("function", FUNCTIONS)
def test_all_unknown_bits_together_raise(function, config_dir):
    """Every unused bit at once raises, naming them all."""
    unknown = sum(1 << position for position in UNUSED_BITS)
    with pytest.raises(
        yamlrocks.YAMLRocksOptionError, match=unknown_bits_message(unknown)
    ):
        call(function, unknown, config_dir)


OUT_OF_RANGE = {
    "negative": -1,
    "negative_flag": -yamlrocks.OPT_YAML_1_1,
    "two_to_the_64": 1 << 64,
    "past_64_bits_with_a_flag": 1 << 64 | yamlrocks.OPT_YAML_1_1,
    "huge": 10**40,
}


@pytest.mark.parametrize("option", OUT_OF_RANGE.values(), ids=OUT_OF_RANGE.keys())
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_outside_64_bits_raises(function, option, config_dir):
    """A negative option, or one past 64 bits, raises YAMLRocksOptionError."""
    if option < 0:
        message = f"^option must not be negative, got {option}{MESSAGE_END}"
    else:
        message = unknown_bits_message(option)

    with pytest.raises(yamlrocks.YAMLRocksOptionError, match=message):
        call(function, option, config_dir)


@pytest.mark.parametrize("option", [True, False])
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_bool_is_a_type_error(function, option, config_dir):
    """A bool option raises TypeError, though `True` is the int 1."""
    message = f"^option must be an int made of OPT_\\* flags, not the bool {option}{MESSAGE_END}"
    with pytest.raises(TypeError, match=message):
        call(function, option, config_dir)


FlagEnum = enum.IntFlag("FlagEnum", {name: bit(name) for name in FLAGS})
FlagIntEnum = enum.IntEnum("FlagIntEnum", {name: bit(name) for name in FLAGS})


@pytest.mark.parametrize("kind", [FlagEnum, FlagIntEnum], ids=["IntFlag", "IntEnum"])
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_int_subclass_is_accepted(function, kind, config_dir):
    """An IntFlag or IntEnum member reads as the int it is."""
    member = kind[KNOWN_FLAG[function]]
    observed = observe(function, member, config_dir)
    assert_returned(observed)
    assert observed == observe(function, int(member), config_dir)


@pytest.mark.skipif(numpy is None, reason="numpy is not installed")
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_numpy_int_is_accepted(function, config_dir):
    """A numpy integer reads as the int it is, through `__index__`."""
    option = bit(KNOWN_FLAG[function])
    observed = observe(function, numpy.uint64(option), config_dir)
    assert_returned(observed)
    assert observed == observe(function, option, config_dir)


def test_option_error_is_a_value_error_and_a_yamlrocks_error(config_dir):
    """YAMLRocksOptionError is caught by `except ValueError` and `except YAMLRocksError`."""
    with pytest.raises(ValueError):
        yamlrocks.loads("a: 1", option=1 << 63)
    with pytest.raises(yamlrocks.YAMLRocksError):
        yamlrocks.loads("a: 1", option=1 << 63)


@pytest.mark.parametrize(
    "option", [1 << 63, -1, True], ids=["unknown", "negative", "bool"]
)
def test_dumps_of_round_trip_document_checks_the_option(option):
    """`dumps` of a round-trip document still rejects an invalid option value."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    error = TypeError if option is True else yamlrocks.YAMLRocksOptionError
    with pytest.raises(error):
        yamlrocks.dumps(document, option=option)


BAD_INPUT = {LOADS: object(), LOADS_ALL: object(), DUMPS: object(), TO_JSON: object()}


# Per function, a flag it does not take.
MISUSED_FLAG = {
    LOADS: "SORT_KEYS",
    LOADS_ALL: "INCLUDES",
    DUMPS: "ROUND_TRIP",
    TO_JSON: "FLOW_STYLE",
}


@pytest.mark.parametrize("misuse", ["unknown-bit", "rule"])
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_is_checked_before_the_input(function, misuse, config_dir):
    """An invalid option, or one breaking a rule, raises before an input that would raise itself is looked at."""
    bad = BAD_INPUT[function]
    entry = getattr(yamlrocks, function)
    option = 1 << 63 if misuse == "unknown-bit" else bit(MISUSED_FLAG[function])
    with pytest.raises(yamlrocks.YAMLRocksOptionError):
        entry(bad, option=option)


WRAPPERS = {
    "load": lambda path, option: yamlrocks.load(path, option=option),
    "load_all": lambda path, option: yamlrocks.load_all(path, option=option),
    "dump": lambda path, option: yamlrocks.dump({"a": 1}, path, option=option),
    "async_loads": lambda path, option: asyncio.run(
        yamlrocks.async_loads("a: 1", option=option)
    ),
    "async_loads_all": lambda path, option: asyncio.run(
        yamlrocks.async_loads_all("a: 1", option=option)
    ),
    "async_load": lambda path, option: asyncio.run(
        yamlrocks.async_load(path, option=option)
    ),
    "async_load_all": lambda path, option: asyncio.run(
        yamlrocks.async_load_all(path, option=option)
    ),
    "async_dump": lambda path, option: asyncio.run(
        yamlrocks.async_dump({"a": 1}, path, option=option)
    ),
}


@pytest.mark.parametrize("wrapper", WRAPPERS.values(), ids=WRAPPERS.keys())
def test_wrappers_pass_the_option_check_through(wrapper, tmp_path):
    """The file and async wrappers reject an invalid option as the core functions do."""
    path = tmp_path / "data.yaml"
    path.write_text("a: 1\n")
    with pytest.raises(yamlrocks.YAMLRocksOptionError):
        wrapper(path, 1 << 63)
    with pytest.raises(TypeError):
        wrapper(path, True)
    # A flag no load takes next to one no dump takes breaks a rule on each.
    with pytest.raises(yamlrocks.YAMLRocksOptionError, match="does not take"):
        wrapper(path, yamlrocks.OPT_SORT_KEYS | yamlrocks.OPT_ROUND_TRIP)


# Each file loader, with the core function whose message it repeats.
LOADER_CORE = {"load": LOADS, "load_all": LOADS_ALL}


@pytest.mark.parametrize(
    "names",
    [
        {"SORT_KEYS"},
        {"ROUND_TRIP", "ANNOTATED"},
        {"ANNOTATE_NUMBERS"},
        {"SINGLE_QUOTES"},
    ],
    ids=["inapplicable", "conflict", "orphan", "mode"],
)
@pytest.mark.parametrize("loader", LOADER_CORE, ids=LOADER_CORE.keys())
def test_file_loaders_raise_the_core_message(loader, names, tmp_path):
    """`load` and `load_all` break a rule with the message `loads` and `loads_all` give."""
    path = tmp_path / "data.yaml"
    path.write_text("a: 1\n")
    option = combine(names)

    with pytest.raises(yamlrocks.YAMLRocksOptionError) as core:
        getattr(yamlrocks, LOADER_CORE[loader])("a: 1\n", option=option)
    with pytest.raises(yamlrocks.YAMLRocksOptionError) as wrapped:
        getattr(yamlrocks, loader)(path, option=option)

    assert str(wrapped.value) == str(core.value)


SAVE_IN_PLACE = {
    "dump": lambda document, option: yamlrocks.dump(document, option=option),
    "async_dump": lambda document, option: asyncio.run(
        yamlrocks.async_dump(document, option=option)
    ),
}


@pytest.mark.parametrize(
    ("option", "error"),
    [
        (1 << 63, yamlrocks.YAMLRocksOptionError),
        (-1, yamlrocks.YAMLRocksOptionError),
        (True, TypeError),
    ],
    ids=["unknown-bit", "negative", "bool"],
)
@pytest.mark.parametrize("save", SAVE_IN_PLACE.values(), ids=SAVE_IN_PLACE.keys())
def test_saving_a_document_in_place_checks_the_option(save, option, error, tmp_path):
    """`dump(doc)` without a target rejects an invalid option and writes nothing."""
    path = tmp_path / "data.yaml"
    path.write_text("a: 1\n")
    document = yamlrocks.load(path, option=yamlrocks.OPT_ROUND_TRIP)
    document["a"] = 2

    with pytest.raises(error):
        save(document, option)
    assert path.read_text() == "a: 1\n"

    save(document, None)
    assert path.read_text() == "a: 2\n"


SAVE_IN_PLACE_WITH = {
    "dump": lambda document, **arguments: yamlrocks.dump(document, **arguments),
    "async_dump": lambda document, **arguments: asyncio.run(
        yamlrocks.async_dump(document, **arguments)
    ),
}


@pytest.mark.parametrize(
    "arguments",
    [{"option": yamlrocks.OPT_SORT_KEYS}, {"option": yamlrocks.OPT_ROUND_TRIP}]
    + [{name: value} for name, value in EMIT_ARGUMENTS.items()]
    + [dict(EMIT_ARGUMENTS)],
    ids=["flag", "load-flag", *EMIT_ARGUMENTS, "all-arguments"],
)
@pytest.mark.parametrize(
    "save", SAVE_IN_PLACE_WITH.values(), ids=SAVE_IN_PLACE_WITH.keys()
)
def test_saving_a_document_in_place_rejects_flags_and_arguments(
    save, arguments, tmp_path
):
    """`dump(doc)` without a target raises on any flag or emit argument, and writes nothing."""
    path = tmp_path / "data.yaml"
    path.write_text("a: 1\n")
    document = yamlrocks.load(path, option=yamlrocks.OPT_ROUND_TRIP)
    document["a"] = 2

    option = arguments.get("option")
    names = [name for name in EMIT_ARGUMENTS if name in arguments]
    if option:
        flags = listed([f"OPT_{name}" for name in FLAGS if option & bit(name)], "or")
        expected = yamlrocks.YAMLRocksOptionError
        message = (
            f"^dump\\(\\) does not take {flags} for a YAMLRocksDocument: it writes "
            f"the document's own layout{MESSAGE_END}"
        )
    else:
        expected, message = TypeError, document_message("dump()", names)

    with pytest.raises(expected, match=message):
        save(document, **arguments)
    assert path.read_text() == "a: 1\n"


class HostileInt(int):
    """An int subclass that fails on everything an error message could ask it."""

    def _refuse(self, *args):
        raise RuntimeError("asked the subclass")

    __lt__ = __and__ = __rand__ = __repr__ = __str__ = __format__ = _refuse


@pytest.mark.parametrize(
    ("value", "reported"),
    [(-1, "-1"), (1 << 64, hex(1 << 64))],
    ids=["negative", "too-large"],
)
@pytest.mark.parametrize("function", FUNCTIONS)
def test_out_of_range_int_subclass_reports_its_plain_value(
    function, value, reported, config_dir
):
    """An out-of-range int subclass raises the option error from its plain value, not its overrides."""
    with pytest.raises(yamlrocks.YAMLRocksOptionError) as raised:
        call(function, HostileInt(value), config_dir)
    assert reported in str(raised.value)


FILE_LOADERS = {
    "load": lambda source, option: yamlrocks.load(source, option=option),
    "load_all": lambda source, option: yamlrocks.load_all(source, option=option),
    "async_load": lambda source, option: asyncio.run(
        yamlrocks.async_load(source, option=option)
    ),
    "async_load_all": lambda source, option: asyncio.run(
        yamlrocks.async_load_all(source, option=option)
    ),
}


@pytest.mark.parametrize(
    ("option", "error"),
    [
        (1 << 63, yamlrocks.YAMLRocksOptionError),
        (True, TypeError),
        ("1", TypeError),
    ],
    ids=["unknown-bit", "bool", "str"],
)
@pytest.mark.parametrize("loader", FILE_LOADERS.values(), ids=FILE_LOADERS.keys())
def test_file_loaders_check_the_option_before_reading(loader, option, error, tmp_path):
    """A file loader rejects an invalid option without reading its stream or opening its path."""
    stream = io.BytesIO(b"a: 1\n")
    with pytest.raises(error):
        loader(stream, option)
    assert stream.tell() == 0

    with pytest.raises(error):
        loader(tmp_path / "missing.yaml", option)


class IndexOnce:
    """An int-like whose `__index__` answers once, then fails."""

    def __init__(self, value):
        self.value = value
        self.asked = False

    def __index__(self):
        if self.asked:
            raise RuntimeError("asked twice")
        self.asked = True
        return self.value


@pytest.mark.parametrize(
    "value", [1 << 64, -1, 1 << 40], ids=["too-large", "negative", "unknown-bit"]
)
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_is_read_through_index_once(function, value, config_dir):
    """An int-like option is asked for its value once, and the error reports that value."""
    with pytest.raises(yamlrocks.YAMLRocksOptionError) as raised:
        call(function, IndexOnce(value), config_dir)
    reported = str(value) if value < 0 else hex(value)
    assert reported in str(raised.value)


@pytest.mark.parametrize("option", [1.0, "1"], ids=["float", "str"])
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_of_another_type_is_a_type_error(function, option, config_dir):
    """A float (even an integral one) or a str raises the int conversion's TypeError."""
    message = f"^'{type(option).__name__}' object cannot be interpreted as an integer{MESSAGE_END}"
    with pytest.raises(TypeError, match=message):
        call(function, option, config_dir)


@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_none_is_no_options(function, config_dir):
    """`option=None` is the same as no flags at all."""
    observed = observe(function, None, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)


@pytest.mark.parametrize("loader", FILE_LOADERS.values(), ids=FILE_LOADERS.keys())
def test_file_loaders_read_an_int_like_option_once(loader):
    """A file loader asks a valid int-like option for its value once, though it checks it early."""
    option = IndexOnce(yamlrocks.OPT_DUPLICATE_KEYS_ERROR)
    result = loader(io.BytesIO(b"a: 1\n"), option)
    assert result in ({"a": 1}, [{"a": 1}])


@pytest.mark.parametrize("function", FUNCTIONS)
def test_negative_option_too_long_for_decimal_is_reported_in_hex(function, config_dir):
    """A negative option past Python's decimal digit limit still raises the option error."""
    value = -(1 << 20000)

    # The limit is a setting of the interpreter, so pin it for this test.
    limit = sys.get_int_max_str_digits()
    sys.set_int_max_str_digits(4300)
    try:
        with pytest.raises(yamlrocks.YAMLRocksOptionError) as raised:
            call(function, value, config_dir)
    finally:
        sys.set_int_max_str_digits(limit)

    assert "must not be negative, got -0x1000" in str(raised.value)


# -- The argument rules -----------------------------------------------------

# The optional load arguments that serve a flag, with the flags each serves.
# Given without any of them, `loads` raises a TypeError.
ARGUMENT_NEEDS: dict[str, tuple[str, ...]] = {
    "include_dir": ("INCLUDES", "SECRETS"),
    "on_missing_secret": ("SECRETS",),
    "on_missing_env_var": ("ENV_VAR",),
}
# The optional load arguments a round-trip load raises on, `loads` and
# `loads_all` alike: the document keeps tags as written.
NOT_FOR_ROUND_TRIP_ARGUMENTS = ("tags", "tag_handler")
RT = yamlrocks.OPT_ROUND_TRIP

ARGUMENT_VALUES = {
    "include_dir": ".",
    "on_missing_secret": print,
    "on_missing_env_var": print,
    # Empty, because an empty registry is given all the same.
    "tags": {},
    "tag_handler": lambda tag, value: value,
}


def needs_message(name):
    """The exact message for argument `name` given to `loads` without its flags."""
    flags = listed([f"OPT_{flag}" for flag in ARGUMENT_NEEDS[name]], "or")
    return f"loads() does not take {name} without {flags}"


def round_trip_message(function, names):
    """The exact message for the arguments `names` given to `function` with OPT_ROUND_TRIP."""
    return (
        f"{function}() does not take {listed(names, 'or')} with OPT_ROUND_TRIP: a "
        "round-trip document keeps tags as written"
    )


def given(*names):
    """The keyword arguments `names`, each with a value that counts as given."""
    return {name: ARGUMENT_VALUES[name] for name in names}


@pytest.mark.parametrize("name", ARGUMENT_NEEDS)
def test_argument_without_its_flag_raises(name):
    """An argument that serves a flag raises when `loads` has none of its flags."""
    message = f"^{re.escape(needs_message(name))}$"
    with pytest.raises(TypeError, match=message):
        yamlrocks.loads("a: 1\n", **given(name))


ARGUMENT_WITH_FLAG = [
    (name, flag) for name, flags in ARGUMENT_NEEDS.items() for flag in flags
]


@pytest.mark.parametrize(
    ("name", "flag"),
    ARGUMENT_WITH_FLAG,
    ids=[f"{name}:{flag}" for name, flag in ARGUMENT_WITH_FLAG],
)
def test_argument_with_its_flag_is_taken(name, flag, config_dir):
    """An argument that serves a flag is taken next to any one of its flags."""
    option = bit(flag)
    arguments = given(name)
    if name == "include_dir" or option & INCLUDE_DIR_FLAGS:
        arguments["include_dir"] = config_dir

    assert yamlrocks.loads("a: 1\n", option=option, **arguments) == {"a": 1}


def test_every_argument_without_its_flag_is_named():
    """Several arguments without their flags raise once, naming each with what it needs."""
    message = (
        "loads() does not take include_dir, on_missing_secret or on_missing_env_var "
        "without the flags they serve: include_dir needs OPT_INCLUDES or "
        "OPT_SECRETS; on_missing_secret needs OPT_SECRETS; on_missing_env_var needs "
        "OPT_ENV_VAR"
    )
    with pytest.raises(TypeError, match=f"^{re.escape(message)}$"):
        yamlrocks.loads("a: 1\n", **given(*ARGUMENT_NEEDS))


# The flags `loads` refuses without an `include_dir`, alone and together: they
# resolve against it, and nothing outside it is read.
FLAGS_NEEDING_INCLUDE_DIR = [("INCLUDES",), ("SECRETS",), ("INCLUDES", "SECRETS")]


def missing_include_dir_message(flags):
    """The exact message for `loads` given `flags` without an `include_dir`."""
    return (
        f"loads() needs include_dir with {listed([f'OPT_{flag}' for flag in flags], 'and')}: "
        "pass the directory to resolve against (nothing outside it is read); load() "
        "with a file path uses the file's own directory"
    )


@pytest.mark.parametrize(
    "flags",
    FLAGS_NEEDING_INCLUDE_DIR,
    ids=["|".join(f) for f in FLAGS_NEEDING_INCLUDE_DIR],
)
def test_flag_without_its_include_dir_raises(flags):
    """A flag that resolves against `include_dir` raises without one, naming every such flag."""
    message = f"^{re.escape(missing_include_dir_message(flags))}$"
    with pytest.raises(TypeError, match=message):
        yamlrocks.loads("a: 1\n", option=combine(set(flags)))


def test_argument_with_its_flag_is_not_named_next_to_one_without():
    """Only the argument without its flag is named, not the ones next to theirs."""
    message = f"^{re.escape(needs_message('on_missing_env_var'))}$"
    with pytest.raises(TypeError, match=message):
        yamlrocks.loads(
            "a: 1\n", option=yamlrocks.OPT_SECRETS, **given(*ARGUMENT_NEEDS)
        )


ROUND_TRIP_ARGUMENT_CASES = [
    (function, names)
    for function in (LOADS, LOADS_ALL)
    for names in (("tags",), ("tag_handler",), NOT_FOR_ROUND_TRIP_ARGUMENTS)
]


@pytest.mark.parametrize(
    ("function", "names"),
    ROUND_TRIP_ARGUMENT_CASES,
    ids=[
        f"{function}:{'|'.join(names)}" for function, names in ROUND_TRIP_ARGUMENT_CASES
    ],
)
def test_tag_resolution_with_round_trip_raises(function, names):
    """`tags` and `tag_handler` raise next to OPT_ROUND_TRIP, an empty registry too."""
    message = f"^{re.escape(round_trip_message(function, names))}$"
    with pytest.raises(TypeError, match=message):
        getattr(yamlrocks, function)("a: 1\n", option=RT, **given(*names))


@pytest.mark.parametrize("function", [LOADS, LOADS_ALL])
def test_tag_resolution_without_round_trip_is_taken(function):
    """`tags` and `tag_handler` are taken on a load that returns Python values."""
    result = getattr(yamlrocks, function)(
        "a: !up b\n",
        tags={"!up": str.upper},
        tag_handler=lambda tag, value: value,
    )
    assert result in ({"a": "B"}, [{"a": "B"}])


@pytest.mark.parametrize(
    "arguments", [{}, {"include_dir": None, "tags": None, "tag_handler": None}]
)
def test_argument_set_to_none_is_not_given(arguments):
    """An argument passed as None counts as not given."""
    assert yamlrocks.loads("a: 1\n", option=RT, **arguments).to_dict() == {"a": 1}


def test_flag_rules_run_before_the_argument_rules():
    """A flag that breaks a rule raises its option error, not the argument's TypeError."""
    with pytest.raises(yamlrocks.YAMLRocksOptionError, match=r"^OPT_UPGRADE_1_1 needs"):
        yamlrocks.loads("a: 1\n", option=yamlrocks.OPT_UPGRADE_1_1, include_dir=".")


def test_arguments_without_their_flag_are_named_before_round_trip_ones():
    """An argument without its flag is named before a tag argument next to round trip."""
    with pytest.raises(TypeError, match=f"^{re.escape(needs_message('include_dir'))}$"):
        yamlrocks.loads("a: 1\n", option=RT, **given("include_dir", "tags"))


@pytest.mark.parametrize(
    ("function", "option", "names"),
    [
        (LOADS, 0, ("include_dir",)),
        (LOADS, RT, ("tags",)),
        (LOADS_ALL, RT, ("tag_handler",)),
    ],
    ids=["loads:include_dir", "loads:tags", "loads_all:tag_handler"],
)
def test_arguments_are_checked_before_the_input(function, option, names):
    """An argument the call cannot take raises before an input that would raise itself is looked at."""
    entry = getattr(yamlrocks, function)
    with pytest.raises(TypeError, match=" does not take "):
        entry(BAD_INPUT[function], option=option, **given(*names))


# The file and async wrappers, each with what they forward and the function
# whose message they give.
ARGUMENT_WRAPPERS = {
    "load": (LOADS, lambda source, **arguments: yamlrocks.load(source, **arguments)),
    "load_all": (
        LOADS_ALL,
        lambda source, **arguments: yamlrocks.load_all(source, **arguments),
    ),
    "async_load": (
        LOADS,
        lambda source, **arguments: asyncio.run(
            yamlrocks.async_load(source, **arguments)
        ),
    ),
    "async_load_all": (
        LOADS_ALL,
        lambda source, **arguments: asyncio.run(
            yamlrocks.async_load_all(source, **arguments)
        ),
    ),
    "async_loads": (
        LOADS,
        lambda source, **arguments: asyncio.run(
            yamlrocks.async_loads(source.getvalue(), **arguments)
        ),
    ),
    "async_loads_all": (
        LOADS_ALL,
        lambda source, **arguments: asyncio.run(
            yamlrocks.async_loads_all(source.getvalue(), **arguments)
        ),
    ),
}


# The wrappers that read a file, and so must raise before opening one.
FILE_WRAPPERS = frozenset({"load", "load_all", "async_load", "async_load_all"})


@pytest.mark.parametrize("name", ARGUMENT_WRAPPERS)
def test_wrappers_raise_on_tag_resolution_with_round_trip(name, tmp_path):
    """Every load wrapper raises on `tags` next to OPT_ROUND_TRIP, as its function does, before reading."""
    function, wrapper = ARGUMENT_WRAPPERS[name]
    message = f"^{re.escape(round_trip_message(function, ['tags']))}$"
    stream = io.BytesIO(b"a: 1\n")
    with pytest.raises(TypeError, match=message):
        wrapper(stream, option=RT, tags={})
    assert stream.tell() == 0

    if name in FILE_WRAPPERS:
        with pytest.raises(TypeError, match=message):
            wrapper(tmp_path / "missing.yaml", option=RT, tags={})


LOAD_ONLY_WRAPPERS = {
    name: wrapper
    for name, (function, wrapper) in ARGUMENT_WRAPPERS.items()
    if function == LOADS
}


@pytest.mark.parametrize(
    "wrapper", LOAD_ONLY_WRAPPERS.values(), ids=LOAD_ONLY_WRAPPERS.keys()
)
def test_wrappers_raise_on_an_argument_without_its_flag(wrapper):
    """Every `loads` wrapper raises on each argument without its flag, naming them all."""
    message = (
        "loads() does not take include_dir, on_missing_secret or on_missing_env_var "
        "without the flags they serve"
    )
    stream = io.BytesIO(b"a: 1\n")
    with pytest.raises(TypeError, match=f"^{re.escape(message)}"):
        wrapper(stream, **given(*ARGUMENT_NEEDS))
    assert stream.tell() == 0


@pytest.mark.parametrize("name", ["load", "async_load"])
def test_file_loader_raises_on_include_dir_before_opening(name, tmp_path):
    """A file loader raises on `include_dir` without its flags before it opens the path."""
    _, wrapper = ARGUMENT_WRAPPERS[name]
    message = f"^{re.escape(needs_message('include_dir'))}$"
    with pytest.raises(TypeError, match=message):
        wrapper(tmp_path / "missing.yaml", include_dir=tmp_path)


def test_load_fills_include_dir_only_for_includes(tmp_path):
    """`load(path)` gives its own directory as include_dir only with OPT_INCLUDES, so no flag set raises."""
    (tmp_path / "part.yaml").write_text("from: part\n")
    path = tmp_path / "config.yaml"
    path.write_text("part: !include part.yaml\n")

    assert yamlrocks.load(path) == {"part": "part.yaml"}
    assert yamlrocks.load(path, option=RT).to_dict() == {"part": "part.yaml"}
    assert yamlrocks.load(path, option=yamlrocks.OPT_INCLUDES) == {
        "part": {"from": "part"}
    }


def test_check_option_names_an_argument_it_knows():
    """The wrappers' option check refuses an argument name it does not know."""
    with pytest.raises(ValueError, match="unknown argument"):
        yamlrocks._check_option(0, "loads", ["schema"])


def _block_root(value):
    """Ask for block style on the root mapping and on every sequence."""
    if isinstance(value, list):
        return yamlrocks.YAMLRocksSequence(value, flow=False)

    if isinstance(value, dict) and "ports" in value:
        return yamlrocks.YAMLRocksMapping(list(value.items()), flow=False)

    return None


def test_represent_lifts_the_indentless_and_flow_style_conflict():
    """A descriptor's block sequence in a flow-style dump follows the indentless flag."""
    data = {"ports": [80, 443], "labels": {"app": "web"}}
    flow = yamlrocks.OPT_FLOW_STYLE
    both = flow | yamlrocks.OPT_INDENTLESS_SEQUENCES

    assert (
        yamlrocks.dumps(data, option=flow, represent=_block_root)
        == b"ports:\n  - 80\n  - 443\nlabels: {app: web}\n"
    )
    assert (
        yamlrocks.dumps(data, option=both, represent=_block_root)
        == b"ports:\n- 80\n- 443\nlabels: {app: web}\n"
    )


def test_the_indentless_and_flow_style_conflict_stays_without_represent():
    """Without `represent` nothing can write a block sequence, so the pair raises."""
    both = yamlrocks.OPT_FLOW_STYLE | yamlrocks.OPT_INDENTLESS_SEQUENCES
    message = CONFLICTS[frozenset({"INDENTLESS_SEQUENCES", "FLOW_STYLE"})]

    with pytest.raises(yamlrocks.YAMLRocksOptionError) as caught:
        yamlrocks.dumps({"ports": [80]}, option=both)

    assert str(caught.value) == message

    # `represent=None` is the same as not passing it.
    with pytest.raises(yamlrocks.YAMLRocksOptionError):
        yamlrocks.dumps({"ports": [80]}, option=both, represent=None)


def test_represent_lifts_no_other_conflict():
    """Only the indentless pair is lifted: another conflict still raises with `represent`."""
    option = (
        yamlrocks.OPT_FLOW_STYLE
        | yamlrocks.OPT_INDENTLESS_SEQUENCES
        | yamlrocks.OPT_INDENT_2
        | yamlrocks.OPT_INDENT_4
    )

    with pytest.raises(yamlrocks.YAMLRocksOptionError) as caught:
        yamlrocks.dumps({"ports": [80]}, option=option, represent=_block_root)

    assert str(caught.value) == CONFLICTS[frozenset({"INDENT_2", "INDENT_4"})]


def test_dump_without_a_target_checks_the_pair_as_dumps_does():
    """`dump` with no target judges the pair by whether `represent` was given."""
    both = yamlrocks.OPT_FLOW_STYLE | yamlrocks.OPT_INDENTLESS_SEQUENCES

    with pytest.raises(yamlrocks.YAMLRocksOptionError):
        yamlrocks.dump({"ports": [80]}, option=both)

    with pytest.raises(TypeError, match="requires a target"):
        yamlrocks.dump({"ports": [80]}, option=both, represent=_block_root)
