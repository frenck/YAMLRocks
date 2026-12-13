"""Implicit timestamp resolution (``OPT_TIMESTAMPS`` and ``OPT_PYYAML_COMPAT``).

YAML 1.2's core schema has no timestamp type, so a date/datetime scalar is a
plain string by default. ``OPT_TIMESTAMPS`` opts into PyYAML-style resolution
under any schema; ``OPT_PYYAML_COMPAT`` implies it. Only plain scalars resolve
(a quoted one stays a string), and an out-of-range value falls back to a string
rather than raising.
"""

from __future__ import annotations

import datetime as dt

import pytest

import yamlrocks

TS = yamlrocks.OPT_TIMESTAMPS
CO = yamlrocks.OPT_PYYAML_COMPAT
V11 = yamlrocks.OPT_YAML_1_1
RT = yamlrocks.OPT_ROUND_TRIP
AN = yamlrocks.OPT_ANNOTATED


def _v(src: bytes, option: int | None = None):
    return (
        yamlrocks.loads(src, option=option)["v"]
        if option
        else yamlrocks.loads(src)["v"]
    )


def test_default_leaves_timestamps_as_strings():
    """Without the flag, a date/datetime scalar is a plain string (YAML 1.2)."""
    assert _v(b"v: 2024-01-15") == "2024-01-15"
    assert _v(b"v: 2024-01-15T13:30:45") == "2024-01-15T13:30:45"


def test_opt_timestamps_resolves_date_and_datetime():
    """OPT_TIMESTAMPS resolves a plain date to date and datetime to datetime."""
    assert _v(b"v: 2024-01-15", TS) == dt.date(2024, 1, 15)
    assert _v(b"v: 2024-01-15T13:30:45", TS) == dt.datetime(2024, 1, 15, 13, 30, 45)


def test_pyyaml_compat_implies_timestamps():
    """OPT_PYYAML_COMPAT resolves timestamps without needing OPT_TIMESTAMPS."""
    assert _v(b"v: 2024-01-15", CO) == dt.date(2024, 1, 15)


def test_timezones_are_aware():
    """`Z` and an explicit offset produce timezone-aware datetimes."""
    assert _v(b"v: 2024-01-15T13:30:45Z", TS) == dt.datetime(
        2024, 1, 15, 13, 30, 45, tzinfo=dt.UTC
    )
    assert _v(b"v: 2024-01-15T13:30:45+05:30", TS) == dt.datetime(
        2024, 1, 15, 13, 30, 45, tzinfo=dt.timezone(dt.timedelta(hours=5, minutes=30))
    )


def test_fractional_seconds_truncate_to_microseconds():
    """Fractional seconds beyond microsecond precision are truncated, like PyYAML."""
    assert _v(b"v: 2024-01-15T13:30:45.123456789", TS) == dt.datetime(
        2024, 1, 15, 13, 30, 45, 123456
    )


def test_naive_datetime_when_no_zone():
    """A datetime with no zone is naive (tzinfo is None)."""
    assert _v(b"v: 2024-01-15T13:30:45", TS).tzinfo is None


def test_quoted_timestamp_stays_a_string():
    """A quoted scalar is explicitly a string, so it never resolves (unlike yaml-rs)."""
    assert _v(b'v: "2024-01-15"', TS) == "2024-01-15"
    assert _v(b"v: '2024-01-15T13:30:45'", CO) == "2024-01-15T13:30:45"


def test_tagged_timestamp_stays_a_string():
    """An explicit tag suppresses implicit resolution."""
    assert _v(b"v: !!str 2024-01-15", TS) == "2024-01-15"


@pytest.mark.parametrize(
    "text",
    [
        b"v: 2024-1-5",  # date-only needs two-digit month/day
        b"v: 2024-13-01",  # month out of range (PyYAML would crash; we keep a string)
        b"v: 2024-02-30",  # not a real calendar date
        b"v: 2024-01-15T25:00:00",  # hour out of range
        b"v: not-a-date",
    ],
)
def test_non_timestamps_and_invalid_fall_back_to_strings(text):
    """A non-timestamp, or a timestamp-shaped but out-of-range value, stays a string."""
    assert isinstance(_v(text, TS), str)


def test_strict_yaml_1_1_does_not_resolve_timestamps():
    """Strict YAML 1.1 keeps its own semantics: dates stay strings, `13:30:45` is
    a sexagesimal int; only compat or the explicit flag resolve timestamps."""
    assert _v(b"v: 2024-01-15", V11) == "2024-01-15"
    assert _v(b"v: 13:30:45", V11) == 48645


def test_round_trip_under_compat_resolves_and_stays_byte_identical():
    """In round-trip mode under compat, to_dict resolves dates while the source
    still re-emits byte-for-byte."""
    src = b"d: 2024-01-15\nt: 2024-01-15T13:30:45Z\n"
    doc = yamlrocks.loads(src, option=RT | CO)
    assert doc.to_dict() == {
        "d": dt.date(2024, 1, 15),
        "t": dt.datetime(2024, 1, 15, 13, 30, 45, tzinfo=dt.UTC),
    }
    assert doc["d"] == dt.date(2024, 1, 15)
    assert doc.to_yaml() == src


def test_round_trip_with_standalone_flag_resolves():
    """The standalone OPT_TIMESTAMPS flag also resolves in round-trip mode, across
    to_dict, indexing, and walk, while the source re-emits byte-for-byte."""
    src = b"d: 2024-01-15\nt: 2024-01-15T13:30:45Z\n"
    doc = yamlrocks.loads(src, option=RT | TS)
    assert doc.to_dict()["d"] == dt.date(2024, 1, 15)
    assert doc["d"] == dt.date(2024, 1, 15)
    assert doc.walk()[0] == (("d",), dt.date(2024, 1, 15))
    assert doc.to_yaml() == src


@pytest.mark.parametrize("option", [TS, CO], ids=["timestamps", "compat"])
def test_annotated_gives_plain_date_without_line(option):
    """Annotated mode gives a plain date, which carries no source location."""
    data = yamlrocks.loads(b"d: 2024-01-15\nq: '2024-01-15'\n", option=AN | option)
    assert type(data["d"]) is dt.date
    assert data["d"] == dt.date(2024, 1, 15)
    # A quoted one stays an annotated string.
    assert data["q"] == "2024-01-15"
    assert data["q"].__line__ == 2


@pytest.mark.parametrize("mode", [0, AN, RT], ids=["plain", "annotated", "round-trip"])
@pytest.mark.parametrize("option", [TS, CO], ids=["timestamps", "compat"])
def test_config_tags_resolve_timestamps(option, mode, tmp_path, monkeypatch):
    """Included files and secrets resolve too. An environment variable is a string."""
    (tmp_path / "day.yaml").write_text("2024-01-15\n")
    (tmp_path / "secrets.yaml").write_text("day: 2024-01-15\n")
    monkeypatch.setenv("YAMLROCKS_DAY", "2024-01-15")
    source = (
        "here: 2024-01-15\n"
        "included: !include day.yaml\n"
        "secret: !secret day\n"
        "env: !env_var YAMLROCKS_DAY\n"
    )

    loaded = yamlrocks.loads(
        source,
        option=option
        | mode
        | yamlrocks.OPT_INCLUDES
        | yamlrocks.OPT_SECRETS
        | yamlrocks.OPT_ENV_VAR,
        include_dir=str(tmp_path),
    )

    day = dt.date(2024, 1, 15)
    data = loaded.to_dict() if mode == RT else loaded
    assert data == {
        "here": day,
        "included": day,
        "secret": day,
        "env": "2024-01-15",
    }


@pytest.mark.parametrize("load", ["annotated_all", "secrets"])
def test_duplicate_timestamp_keys_compare_by_value(load, tmp_path):
    """Two spellings of one timestamp repeat a key only where they resolve."""
    source = "2024-01-15 10:00:00: a\n2024-01-15T10:00:00: b\n"

    def read(option):
        option |= yamlrocks.OPT_DUPLICATE_KEYS_ERROR
        if load == "annotated_all":
            return yamlrocks.loads_all(source, option=option | AN)[0]
        return yamlrocks.loads(
            source, option=option | yamlrocks.OPT_SECRETS, include_dir=str(tmp_path)
        )

    assert len(read(0)) == 2
    with pytest.raises(yamlrocks.YAMLRocksDuplicateKeyError, match="at line 2"):
        read(TS)


# One moment, in two time zones.
NOON_UTC = "2024-01-15T12:00:00Z"
NOON_UTC_IN_INDIA = "2024-01-15T17:30:00+05:30"


def _load(path, source, option, tmp_path, **kwargs):
    """Load `source` on `path`, as plain data."""
    if path == "secrets":
        option |= yamlrocks.OPT_SECRETS
        kwargs["include_dir"] = str(tmp_path)
    option |= {"annotated": AN, "round-trip": RT, "compat": CO}.get(path, 0) | TS
    loaded = yamlrocks.loads(source, option=option, **kwargs)
    return loaded.to_dict() if path == "round-trip" else loaded


ALL_LOADS = ["loads", "annotated", "secrets", "compat", "round-trip"]


@pytest.mark.parametrize("path", ALL_LOADS)
@pytest.mark.parametrize("key", ["{}", "? [{}]\n"], ids=["scalar", "sequence"])
def test_one_moment_in_two_time_zones_repeats_a_key(key, path, tmp_path):
    """The duplicate check reports two keys Python keeps one of."""
    source = "".join(
        f"{key.format(moment)}: x\n" for moment in (NOON_UTC, NOON_UTC_IN_INDIA)
    )

    assert len(_load(path, source, 0, tmp_path)) == 1
    with pytest.raises(
        yamlrocks.YAMLRocksDuplicateKeyError, match=r"2024-01-15T17:30:00\+05:30"
    ):
        _load(path, source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path)


@pytest.mark.parametrize("path", ALL_LOADS)
@pytest.mark.parametrize(
    "other",
    ["2024-01-15T12:00:00", "2024-01-15T12:00:00+05:30", "2024-01-15"],
    ids=["no-zone", "other-moment", "date"],
)
def test_other_timestamps_are_keys_of_their_own(other, path, tmp_path):
    """A timestamp without a zone, a date and another moment do not repeat a key."""
    source = f"{NOON_UTC}: x\n{other}: y\n"

    loaded = _load(path, source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path)

    assert list(loaded.values()) == ["x", "y"]


@pytest.mark.parametrize("path", ALL_LOADS)
@pytest.mark.parametrize("merge_first", [True, False])
def test_an_own_key_wins_over_the_same_moment_merged_in(merge_first, path, tmp_path):
    """A merge does not replace a key that names the same moment in another zone."""
    entries = ["<<: *base", f"{NOON_UTC}: own"]
    if not merge_first:
        entries.reverse()
    source = (
        f"base: &base\n  {NOON_UTC_IN_INDIA}: merged\n"
        f"data:\n  {entries[0]}\n  {entries[1]}\n"
    )

    data = _load(path, source, 0, tmp_path)["data"]

    assert list(data.values()) == ["own"]


@pytest.mark.parametrize("path", ["loads", "annotated", "secrets", "compat"])
def test_a_handler_can_tell_time_zones_apart(path, tmp_path):
    """Under a handled tag timestamps keep their zone, so two zones are two keys."""
    source = f"? !t [{NOON_UTC}]\n: x\n? !t [{NOON_UTC_IN_INDIA}]\n: y\n"

    loaded = _load(
        path, source, yamlrocks.OPT_DUPLICATE_KEYS_ERROR, tmp_path, tags={"!t": repr}
    )

    assert list(loaded.values()) == ["x", "y"]


def test_dumped_date_round_trips_under_compat():
    """A Python date/datetime dumps to a timestamp scalar that reloads to the same
    value under compat."""
    for obj in [
        dt.date(2024, 1, 15),
        dt.datetime(2024, 1, 15, 13, 30, 45),
        dt.datetime(2024, 1, 15, 13, 30, 45, tzinfo=dt.UTC),
    ]:
        out = yamlrocks.dumps({"v": obj})
        assert yamlrocks.loads(out, option=CO)["v"] == obj
