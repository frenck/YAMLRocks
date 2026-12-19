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

import pytest

import yamlrocks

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
TO_JSON_ONLY = frozenset({TO_JSON})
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
    # Indent 2 is what `dumps` does anyway, so only `to_json` reads this one.
    "INDENT_2": TO_JSON_ONLY,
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
# and strings a 1.1 reader would not read back as strings.
VALUE = {
    "zeta": None,
    "alpha": {"nested": [1, "two", {"three": None}], "flag": "yes", "letter": "y"},
    "quoted": "a: b",
    "naive": dt.datetime(2024, 1, 15, 13, 30, 45, 123456),
    "aware": dt.datetime(2024, 1, 15, 13, 30, 45, 123456, tzinfo=dt.UTC),
    "point": Point(1, 2),
}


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

WITNESSES: dict[str, tuple[frozenset[str], dict]] = {
    "YAML_1_1_WARN": (frozenset({"YAML_1_1"}), {}),
    "ANNOTATE_NUMBERS": (frozenset({"ANNOTATED"}), {"document": NUMBERS}),
    "INCLUDE_DIR_RECURSIVE": (frozenset({"INCLUDES"}), {}),
    "SECRET_NOT_FOUND_WARN": (frozenset({"SECRETS"}), {"document": MISSING_SECRET}),
    "ENV_VAR_NOT_FOUND_WARN": (frozenset({"ENV_VAR"}), {"document": MISSING_ENV}),
    "DUPLICATE_KEYS_ERROR": (frozenset(), {"document": DUPLICATE_KEYS}),
    "DUPLICATE_KEYS_WARN": (frozenset(), {"document": DUPLICATE_KEYS}),
    "REJECT_COMPLEX_KEYS": (frozenset(), {"document": COMPLEX_KEY}),
}
# A load only stores a write style on a round-trip document.
LOAD_WITNESSES = {name: (frozenset({"ROUND_TRIP"}), {}) for name in WRITE_STYLE_ON_LOAD}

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
    """A flag the spec says a function reads really changes what the call does."""
    if name == "SERIALIZE_NUMPY":
        numpy = pytest.importorskip("numpy")
        base, inputs = frozenset(), {"value": {"array": numpy.array([1, 2])}}
    elif function in READ and name in LOAD_WITNESSES:
        base, inputs = LOAD_WITNESSES[name]
    else:
        base, inputs = WITNESSES.get(name, (frozenset(), {}))

    # The call without the flag may raise: a missing secret does, until its
    # warn flag turns the error into a log line.
    without = observe(function, combine(base), config_dir, **inputs)
    assert observe(function, combine(base | {name}), config_dir, **inputs) != without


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

    # A flag that does not apply leaves the call as the other flag alone has it.
    for name, other in ((first, second), (second, first)):
        if function not in FLAGS[name]:
            assert observed == observe(function, bit(other), config_dir)

    if function in READ:
        assert_same_data_on_every_path(function, option, config_dir)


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
def test_dumps_of_round_trip_document_ignores_every_flag(names, config_dir):
    """`dumps` writes a round-trip document from its own layout, whatever the option."""
    document = yamlrocks.loads(DOCUMENT, option=yamlrocks.OPT_ROUND_TRIP)
    assert yamlrocks.dumps(document, option=combine(names)) == yamlrocks.dumps(document)


# -- Values that are not a set of known flags -------------------------------

UNKNOWN_BITS = list(range(len(FLAGS), 64))


@pytest.mark.parametrize("position", UNKNOWN_BITS, ids=lambda n: f"bit_{n}")
@pytest.mark.parametrize("function", FUNCTIONS)
def test_unknown_bit_is_ignored(function, position, config_dir):
    """A bit above the known flags is accepted and ignored."""
    observed = observe(function, 1 << position, config_dir)
    assert_returned(observed)
    assert observed == observe(function, 0, config_dir)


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
