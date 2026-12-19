"""What every option flag does today, alone and in pairs, per function.

The ``option`` argument of ``loads``, ``loads_all``, ``dumps`` and ``to_json``
is a bitmask of ``OPT_*`` flags. Today very little of it is validated: an
unknown bit is ignored, a write flag is ignored on ``loads``, a read flag on
``dumps``, and a conflicting pair quietly picks a winner. This file pins that
behaviour, so a refactor of the option parsing cannot change it by accident
and a deliberate change (making misuse raise) shows up as an edit of the spec
below, not as a surprise.

``FLAGS`` is the spec: which functions read each flag. Everything else is
derived from it plus two short lists, ``RAISING_COMBINATIONS`` and
``INAPPLICABLE_FLAG_ERROR``.
"""

from __future__ import annotations

import contextlib
import dataclasses
import datetime as dt
import itertools
import logging
import re

import pytest

import yamlrocks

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
# `loads_all` takes no `include_dir` and rejects the include, secret and env var
# flags outright, so they and their modifiers only ever do something in `loads`.
LOADS_ONLY = frozenset({LOADS})
DUMPS_ONLY = frozenset({DUMPS})
# The schema flags pick the schema to read with, and on `dumps` the schema to
# quote for. The write style flags are stored by a round-trip load for later
# edits, and `dumps` uses them directly.
READ_AND_DUMPS = READ | DUMPS_ONLY

# The spec. Every flag the library exports, in bit order, with the functions
# that read it. A function not listed ignores the flag today.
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
# the way to say so. It is valid there, so misuse checks must not reject it, but
# it changes nothing.
NAMES_THE_DEFAULT = frozenset({(DUMPS, "INDENT_2")})

# What a function does today with a flag that does not apply to it: nothing, the
# call succeeds as if the flag were not set. Making misuse raise is a change of
# this one line, to the exception the misuse should raise.
INAPPLICABLE_FLAG_ERROR: type[Exception] | None = None

# The flag combinations that raise today on a function, whatever else is set.
RAISING_COMBINATIONS: list[tuple[str, frozenset[str], type[Exception]]] = [
    (LOADS_ALL, frozenset({"INCLUDES"}), ValueError),
    (LOADS_ALL, frozenset({"SECRETS"}), ValueError),
    (LOADS_ALL, frozenset({"ENV_VAR"}), ValueError),
    (DUMPS, frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE"}), ValueError),
    # A load stores the null style only for a round-trip document, so the
    # conflict only surfaces there.
    (LOADS, frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE", "ROUND_TRIP"}), ValueError),
    (
        LOADS_ALL,
        frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE", "ROUND_TRIP"}),
        ValueError,
    ),
]

# The flags that pick which load path runs, rather than what the data is.
PATH_FLAGS = frozenset({"ROUND_TRIP", "ANNOTATED"})
# Flags a load reads that never change the loaded data: they style a later
# write of a round-trip document.
WRITE_STYLE_ON_LOAD = frozenset({"SINGLE_QUOTES", "NULL_AS_KEYWORD", "NULL_AS_TILDE"})
# Flags the round-trip path ignores: it models the source, not Python values.
IGNORED_BY_ROUND_TRIP = frozenset({"PASSTHROUGH_TAG", "REJECT_COMPLEX_KEYS"})

ENV_NAME = "YAMLROCKS_OPTION_MATRIX"
MISSING_ENV_NAME = "YAMLROCKS_OPTION_MATRIX_UNSET"

# One document that gives most read flags something to do: a 1.1 only boolean,
# a timestamp, a null, nesting, a tag, a string that needs quotes, and the
# include, secret and env var tags (plain strings unless their flag is on).
DOCUMENT = f"""\
enabled: yes
when: 2024-01-15
nothing: null
nested:
  list: [1, two, {{three: 3.5}}]
  map: {{inner: value}}
tagged: !custom thing
quoted: "a: b"
part: !include part.yaml
items: !include_dir_list items
secret: !secret password
env: !env_var {ENV_NAME}
"""

# What a round-trip document gets assigned before it is written, so the write
# style a load stores shows up in the output.
EDIT = {"nothing": None, "quoted": "a: b", "list": [1, 2]}


@dataclasses.dataclass
class Point:
    """A dataclass for `dumps` and `to_json` to serialize."""

    x: int
    y: int


# One value that gives most write flags something to do: None, nesting,
# unsorted keys, datetimes with microseconds (naive and in UTC), a dataclass,
# strings a 1.1 reader would not read back as strings, and a numpy array when
# numpy is installed.
VALUE = {
    "zeta": None,
    "alpha": {"nested": [1, "two", {"three": None}], "flag": "yes", "letter": "y"},
    "quoted": "a: b",
    "naive": dt.datetime(2024, 1, 15, 13, 30, 45, 123456),
    "aware": dt.datetime(2024, 1, 15, 13, 30, 45, 123456, tzinfo=dt.UTC),
    "point": Point(1, 2),
}
if numpy is not None:
    VALUE["array"] = numpy.array([1, 2])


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


def expected_error(function, option):
    """The exception `function` raises today under `option`, or None."""
    names = names_in(option)
    for raising_function, combination, error in RAISING_COMBINATIONS:
        if raising_function == function and combination <= names:
            return error

    if INAPPLICABLE_FLAG_ERROR and any(function not in FLAGS[n] for n in names):
        return INAPPLICABLE_FLAG_ERROR

    return None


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


def call(function, option, config_dir, *, document=DOCUMENT, value=VALUE):
    """Call `function` under `option` on the shared input, or the one given."""
    if function == LOADS:
        return yamlrocks.loads(document, option=option, include_dir=config_dir)

    if function == LOADS_ALL:
        stream = f"---\n{document}---\nsecond: [a, b]\n"
        return yamlrocks.loads_all(stream, option=option)

    encode = yamlrocks.dumps if function == DUMPS else yamlrocks.to_json
    return encode(value, option=option, default=fallback)


def plain(value):
    """`value` as plain Python data, with every annotated subclass undone."""
    if isinstance(value, yamlrocks.YAMLRocksTag):
        return ("tag", value.tag, plain(value.value))

    if isinstance(value, dict):
        return {plain(key): plain(item) for key, item in value.items()}

    if isinstance(value, list):
        return [plain(item) for item in value]

    if isinstance(value, tuple):
        return tuple(plain(item) for item in value)

    # `bool` cannot be subclassed, so an annotated `int` is never a `bool`.
    for base in (str, float, int):
        if isinstance(value, base) and not isinstance(value, bool):
            return base(value)

    return value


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


class _Collect(logging.Handler):
    """A logging handler that keeps every message it sees."""

    def __init__(self):
        super().__init__(logging.DEBUG)
        self.messages: list[str] = []

    def emit(self, record):
        self.messages.append(record.getMessage())


@contextlib.contextmanager
def logged():
    """Collect what the `yamlrocks` logger says inside the block."""
    logger = logging.getLogger("yamlrocks")
    handler = _Collect()
    level = logger.level
    logger.addHandler(handler)
    logger.setLevel(logging.DEBUG)
    try:
        yield handler.messages
    finally:
        logger.removeHandler(handler)
        logger.setLevel(level)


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


def assert_same_data_on_every_path(function, option, config_dir):
    """The plain, annotated and round-trip loads agree on the data under `option`."""
    names = names_in(option)
    data_names = (names & {n for n in FLAGS if function in FLAGS[n]}) - (
        PATH_FLAGS | WRITE_STYLE_ON_LOAD
    )
    data_option = combine(data_names)
    round_trip_option = combine(data_names - IGNORED_BY_ROUND_TRIP)

    plain_data = data(call(function, data_option, config_dir))
    annotated_data = data(call(function, data_option | bit("ANNOTATED"), config_dir))
    assert annotated_data == plain_data

    round_trip_data = data(
        call(function, round_trip_option | bit("ROUND_TRIP"), config_dir)
    )
    assert round_trip_data == data(call(function, round_trip_option, config_dir))

    # The call itself gives the data of the path it selects.
    expected = round_trip_data if "ROUND_TRIP" in names else plain_data
    assert data(call(function, option, config_dir)) == expected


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
    """A flag that does not apply to a function does what the spec says (ignored today)."""
    option = bit(name)
    error = expected_error(function, option)
    if error:
        with pytest.raises(error):
            call(function, option, config_dir)
        return

    observed = observe(function, option, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)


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


# For each writer flag, a regex its effect leaves in the output of the shared
# value, and that the output without it lacks.
MARKERS: dict[str, bytes] = {
    "YAML_1_1": rb"""letter: ["']y["']""",
    "PYYAML_COMPAT": rb"""naive: ["']2024""",
    "INDENT_4": rb"\n    \w",
    "INDENTLESS_SEQUENCES": rb"\n( *)nested:\n\1- 1",
    "FLOW_STYLE": rb"\{(zeta|alpha): ",
    "SORT_KEYS": rb"alpha.*zeta",
    "EXPLICIT_START": rb"\A---",
    "EXPLICIT_END": rb"\.\.\.\n\Z",
    "SINGLE_QUOTES": rb"quoted: 'a: b'",
    "NULL_AS_KEYWORD": rb"zeta: null",
    "NULL_AS_TILDE": rb"zeta: ~",
    "SERIALIZE_NUMPY": rb'array"?:\s*[\[-]\s*1',
    "PASSTHROUGH_DATETIME": rb"fallback datetime",
    "PASSTHROUGH_DATACLASS": rb"fallback Point",
    "OMIT_MICROSECONDS": rb"13:30:45(?!\.)",
    "NAIVE_UTC": rb"""naive"?:\s*["']?2024-01-15T13:30:45(\.123456)?(\+00:00|Z)""",
    "UTC_Z": rb"""aware"?:\s*["']?2024-01-15T13:30:45(\.123456)?Z""",
}
# JSON indents differently, and only `to_json` shows INDENT_2.
JSON_MARKERS = {**MARKERS, "INDENT_2": rb'\n  "', "INDENT_4": rb'\n    "'}


def marked(function, name, output):
    """Whether the effect of flag `name` shows in the output of `function`."""
    markers = JSON_MARKERS if function == TO_JSON else MARKERS
    return re.search(markers[name], output, re.DOTALL) is not None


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
# A passthrough datetime leaves no timestamp for them to change.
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
    frozenset({"PASSTHROUGH_DATETIME", "OMIT_MICROSECONDS"}): wins(
        "PASSTHROUGH_DATETIME"
    ),
    frozenset({"PASSTHROUGH_DATETIME", "NAIVE_UTC"}): wins("PASSTHROUGH_DATETIME"),
    frozenset({"PASSTHROUGH_DATETIME", "UTC_Z"}): wins("PASSTHROUGH_DATETIME"),
}

# Writer pairs that interact, per function. Every other pair of writer flags
# must show both markers and differ from each flag alone, so dropping either
# flag fails.
WRITER_INTERACTIONS: dict[tuple[str, frozenset[str]], Interaction] = {
    **{(DUMPS, pair): result for pair, result in DATETIME_INTERACTIONS.items()},
    **{(TO_JSON, pair): result for pair, result in DATETIME_INTERACTIONS.items()},
    (TO_JSON, frozenset({"INDENT_2", "INDENT_4"})): wins("INDENT_4"),
    # PyYAML's variant of 1.1 wins: a bare `y` stays unquoted.
    (DUMPS, frozenset({"YAML_1_1", "PYYAML_COMPAT"})): wins("PYYAML_COMPAT"),
    # PYYAML_COMPAT shows by quoting the timestamps, which passthrough removes.
    (DUMPS, frozenset({"PYYAML_COMPAT", "PASSTHROUGH_DATETIME"})): wins(
        "PASSTHROUGH_DATETIME"
    ),
    (DUMPS, frozenset({"SINGLE_QUOTES", "YAML_1_1"})): both(
        "SINGLE_QUOTES", "YAML_1_1", rb"letter: 'y'"
    ),
    (DUMPS, frozenset({"SINGLE_QUOTES", "PYYAML_COMPAT"})): both(
        "SINGLE_QUOTES", "PYYAML_COMPAT", rb"naive: '2024"
    ),
    # Flow style has no block layout to indent, and writes a null as `null`.
    (DUMPS, frozenset({"FLOW_STYLE", "INDENT_4"})): wins("FLOW_STYLE"),
    (DUMPS, frozenset({"FLOW_STYLE", "INDENTLESS_SEQUENCES"})): wins("FLOW_STYLE"),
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
        with pytest.raises(error):
            call(function, option, config_dir)
        return

    observed = observe(function, option, config_dir)
    assert_returned(observed)

    # A flag that changes nothing leaves the call as the other flag alone has it.
    for name, other in ((first, second), (second, first)):
        if inert(function, name):
            assert observed == observe(function, bit(other), config_dir)

    if function in READ:
        assert_same_data_on_every_path(function, option, config_dir)

    both_act = not (inert(function, first) or inert(function, second))
    if function in WRITE and both_act:
        if numpy is None and "SERIALIZE_NUMPY" in (first, second):
            return
        assert_writer_pair(function, first, second, config_dir)


@pytest.mark.parametrize(
    ("function", "combination", "error"),
    RAISING_COMBINATIONS,
    ids=[
        f"{function}:{'|'.join(sorted(c))}" for function, c, _ in RAISING_COMBINATIONS
    ],
)
def test_raising_combination(function, combination, error, config_dir):
    """Each combination that raises today raises its error."""
    with pytest.raises(error):
        call(function, combine(combination), config_dir)


def test_null_style_conflict_is_fine_on_to_json(config_dir):
    """`to_json` has no null style, so the two null flags together do not raise."""
    option = combine({"NULL_AS_KEYWORD", "NULL_AS_TILDE"})
    assert observe(TO_JSON, option, config_dir) == observe(TO_JSON, 0, config_dir)


# -- Load interactions ------------------------------------------------------

LOAD_PATHS = {
    "plain": frozenset(),
    "annotated": frozenset({"ANNOTATED"}),
    "round_trip": frozenset({"ROUND_TRIP"}),
}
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


LOAD_CASES = [
    (function, path, names, document, expected)
    for function in (LOADS, LOADS_ALL)
    for path in LOAD_PATHS
    for _, names, document, expected in load_cases()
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
        """The first document's data and the warnings logged loading it."""
        with logged() as messages:
            result = call(function, option, config_dir, document=document)
        if function == LOADS_ALL:
            result = result[0]
        return data(result), tuple(messages)

    if expected.raises:
        with logged() as messages, pytest.raises(expected.raises):
            call(function, option, config_dir, document=document)
        assert not messages
        return

    loaded, messages = load(option)
    assert loaded == shape(expected.data)
    assert len(messages) == len(expected.warnings), messages
    for message, text in zip(messages, expected.warnings, strict=True):
        assert text in message, messages

    # The warnings read the same on every path, positions included.
    assert messages == load(combine(names))[1]


# -- Today's silent winners -------------------------------------------------


@pytest.mark.parametrize("function", [DUMPS, TO_JSON])
def test_indent_4_wins_over_indent_2(function, config_dir):
    """With both indent flags set, the output is indented by 4."""
    both = call(function, combine({"INDENT_2", "INDENT_4"}), config_dir)
    assert both == call(function, bit("INDENT_4"), config_dir)
    assert both != call(function, bit("INDENT_2"), config_dir)
    assert b"\n    " in both


def test_round_trip_wins_over_annotated(config_dir):
    """With both path flags set, `loads` returns a round-trip document."""
    option = combine({"ROUND_TRIP", "ANNOTATED"})
    assert isinstance(call(LOADS, option, config_dir), yamlrocks.YAMLRocksDocument)
    documents = call(LOADS_ALL, option, config_dir)
    assert all(isinstance(d, yamlrocks.YAMLRocksDocument) for d in documents)


@pytest.mark.parametrize("function", [LOADS, LOADS_ALL, DUMPS])
def test_pyyaml_compat_wins_over_yaml_1_1(function, config_dir):
    """With both schema flags set, the PyYAML variant wins: a bare `y` is a string."""
    letter = {"document": "letter: y\n", "value": {"letter": "y"}}
    both = observe(
        function, combine({"YAML_1_1", "PYYAML_COMPAT"}), config_dir, **letter
    )
    assert both == observe(function, bit("PYYAML_COMPAT"), config_dir, **letter)
    assert both != observe(function, bit("YAML_1_1"), config_dir, **letter)


@pytest.mark.parametrize("function", [LOADS, LOADS_ALL])
def test_duplicate_keys_error_wins_over_warn(function, config_dir):
    """With both duplicate key flags set, a duplicate key raises and logs nothing."""
    option = combine({"DUPLICATE_KEYS_ERROR", "DUPLICATE_KEYS_WARN"})
    with logged() as messages, pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError):
        call(function, option, config_dir, document=DUPLICATE_KEYS)
    assert not messages


# A modifier, the flag it modifies, and an input it would change with that flag.
ORPHANS = [
    ("ANNOTATE_NUMBERS", "ANNOTATED", NUMBERS),
    ("INCLUDE_DIR_RECURSIVE", "INCLUDES", DOCUMENT),
    ("SECRET_NOT_FOUND_WARN", "SECRETS", MISSING_SECRET),
    ("ENV_VAR_NOT_FOUND_WARN", "ENV_VAR", MISSING_ENV),
]


@pytest.mark.parametrize(
    ("modifier", "_needs", "document"),
    ORPHANS,
    ids=[f"{modifier}_without_{needs}" for modifier, needs, _ in ORPHANS],
)
def test_orphan_modifier_changes_nothing(modifier, _needs, document, config_dir):
    """A modifier without the flag it modifies leaves the load as it was."""
    for function in (LOADS, LOADS_ALL):
        observed = observe(function, bit(modifier), config_dir, document=document)
        assert_returned(observed)
        assert observed == observe(function, 0, config_dir, document=document)


@pytest.mark.parametrize("name", sorted(IGNORED_BY_ROUND_TRIP))
@pytest.mark.parametrize("function", [LOADS, LOADS_ALL])
def test_round_trip_ignores_python_value_flags(function, name, config_dir):
    """Under ROUND_TRIP, PASSTHROUGH_TAG and REJECT_COMPLEX_KEYS change nothing."""
    document = f"{COMPLEX_KEY}tagged: !custom thing\n"
    round_trip = bit("ROUND_TRIP")
    observed = observe(function, round_trip | bit(name), config_dir, document=document)
    assert_returned(observed)
    assert observed == observe(function, round_trip, config_dir, document=document)


@pytest.mark.parametrize("name", sorted(WRITE_STYLE_ON_LOAD))
@pytest.mark.parametrize("function", [LOADS, LOADS_ALL])
def test_write_style_changes_nothing_without_round_trip(function, name, config_dir):
    """Without ROUND_TRIP, SINGLE_QUOTES and the null flags change nothing on a load."""
    for path in (0, bit("ANNOTATED")):
        observed = observe(function, path | bit(name), config_dir)
        assert_returned(observed)
        assert observed == observe(function, path, config_dir)


@pytest.mark.parametrize(
    "names",
    [frozenset({name}) for name in FLAGS]
    + [frozenset({"NULL_AS_KEYWORD", "NULL_AS_TILDE"})],
    ids=[*FLAGS, "NULL_AS_KEYWORD|NULL_AS_TILDE"],
)
@pytest.mark.parametrize("edited", [False, True], ids=["unmodified", "edited"])
def test_dumps_of_round_trip_document_ignores_every_flag(edited, names, config_dir):
    """`dumps` writes a round-trip document from its own layout, whatever the option."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    # An unmodified document is written from its cached source; an edited one
    # goes through the emitter, where an option could reach the output.
    if edited:
        document["edited"] = EDIT
        document["quoted"] = "c: d"

    expected = yamlrocks.dumps(document)
    assert yamlrocks.dumps(document, option=combine(names)) == expected


# -- Values that are not a set of known flags -------------------------------

UNKNOWN_BITS = list(range(len(FLAGS), 64))
# Per function, a known flag that changes the result, to set next to an
# unknown bit.
KNOWN_FLAG = {
    LOADS: "YAML_1_1",
    LOADS_ALL: "YAML_1_1",
    DUMPS: "SORT_KEYS",
    TO_JSON: "INDENT_4",
}


@pytest.mark.parametrize("position", UNKNOWN_BITS, ids=lambda n: f"bit_{n}")
@pytest.mark.parametrize("function", FUNCTIONS)
def test_unknown_bit_is_ignored(function, position, config_dir):
    """A bit above the known flags is ignored, alone and next to a known flag."""
    unknown = 1 << position
    observed = observe(function, unknown, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)

    known = bit(KNOWN_FLAG[function])
    with_known = observe(function, unknown | known, config_dir)
    assert_returned(with_known)
    assert with_known == observe(function, known, config_dir)
    assert with_known != observed


@pytest.mark.parametrize("function", FUNCTIONS)
def test_all_unknown_bits_together_are_ignored(function, config_dir):
    """Every bit above the known flags at once is accepted and ignored."""
    unknown = (1 << 64) - (1 << len(FLAGS))
    observed = observe(function, unknown, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)


@pytest.mark.parametrize("option", [-1, 1 << 64], ids=["negative", "past_64_bits"])
@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_outside_64_bits_overflows(function, option, config_dir):
    """A negative option, or one past 64 bits, raises OverflowError."""
    with pytest.raises(OverflowError):
        call(function, option, config_dir)


@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_true_is_yaml_1_1(function, config_dir):
    """`option=True` is the integer 1, which is OPT_YAML_1_1."""
    assert observe(function, True, config_dir) == observe(
        function, yamlrocks.OPT_YAML_1_1, config_dir
    )


@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_float_is_a_type_error(function, config_dir):
    """A float option raises TypeError, even an integral one."""
    with pytest.raises(TypeError):
        call(function, 1.0, config_dir)


@pytest.mark.parametrize("function", FUNCTIONS)
def test_option_none_is_no_options(function, config_dir):
    """`option=None` is the same as no flags at all."""
    observed = observe(function, None, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)
