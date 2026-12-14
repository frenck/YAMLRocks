"""The comparison behind the ``load_paths`` fuzz target.

The target only reports what ``fuzz/load_paths.py`` notices, so these tests hold
that comparison to finding a difference between two ways to load.
"""

from __future__ import annotations

import datetime
import importlib.util
import pathlib
from types import ModuleType

import pytest

import yamlrocks

CHECKS = pathlib.Path(__file__).resolve().parents[2] / "fuzz" / "load_paths.py"
_HOUR = datetime.timedelta(hours=1)


@pytest.fixture
def load_paths(monkeypatch) -> ModuleType:
    """The module the fuzz target runs, held to the default options."""
    spec = importlib.util.spec_from_file_location("load_paths", CHECKS)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "OPTIONS", [0])
    return module


@pytest.mark.parametrize(
    "source",
    [
        "a: 1\nb: [true, 1.5, .nan, {c: d}]\n",
        "a: &x [1]\nb: *x\n",
        "---\n---\na: 1\n",
        "a: !secret missing\n",
        "!secret a: 1\n",
        "a: [\n",
        "",
        pytest.param("9" * 5000, id="too-long-integer"),
        pytest.param("a: 1\n---\n" + "9" * 5000, id="too-long-integer-later"),
    ],
)
def test_loads_that_agree_pass(load_paths, source):
    """Inputs every load reads or rejects alike are no finding."""
    load_paths.check(source)


def test_a_secrets_file_nearby_is_not_read(load_paths, monkeypatch, tmp_path):
    """A finding does not depend on the directory the target runs in."""
    (tmp_path / "secrets.yaml").write_text("a: resolved\n")
    monkeypatch.chdir(tmp_path)

    load_paths.check("b: !secret a\n")


@pytest.mark.parametrize(
    "source",
    ["? &a !t k\n: 1\n? *a\n: 2\n", "? [!t k]\n: 1\n<<: {? [!t k] : 2}\n"],
)
def test_a_mapping_with_a_tagged_key_is_not_compared(load_paths, monkeypatch, source):
    """Whether two equal tagged keys are one entry is a known difference."""
    monkeypatch.setattr(load_paths, "OPTIONS", [yamlrocks.OPT_PASSTHROUGH_TAG])

    load_paths.check(source)


@pytest.mark.parametrize(
    ("function", "mode"),
    [
        ("loads", yamlrocks.OPT_ANNOTATED),
        ("loads", yamlrocks.OPT_SECRETS),
        ("loads_all", yamlrocks.OPT_ANNOTATED),
        ("loads_all", yamlrocks.OPT_ROUND_TRIP),
        ("loads_all", 0),
    ],
)
def test_one_load_that_differs_is_a_finding(load_paths, monkeypatch, function, mode):
    """A difference in any one of the compared loads is reported."""
    real = getattr(yamlrocks, function)

    def other_document(text, *, option, **rest):
        return real("a: 2\n" if option == mode else text, option=option, **rest)

    monkeypatch.setattr(yamlrocks, function, other_document)
    with pytest.raises(AssertionError, match="disagree"):
        load_paths.check("a: 1\n")


@pytest.mark.parametrize("source", ["a: 2\n", "a: [\n"])
def test_compat_loads_must_reject_a_second_document(load_paths, monkeypatch, source):
    """Only the rejection of the second document itself is a known difference."""
    monkeypatch.setattr(load_paths, "OPTIONS", [yamlrocks.OPT_PYYAML_COMPAT])
    stream = "a: 1\n---\nb: 2\n"
    load_paths.check(stream)

    real = yamlrocks.loads
    monkeypatch.setattr(yamlrocks, "loads", lambda text, **rest: real(source, **rest))
    with pytest.raises(AssertionError, match=r"^loads disagrees"):
        load_paths.check(stream)


@pytest.mark.parametrize(
    ("left", "right"),
    [
        (1, True),
        (1, 1.0),
        (0.0, -0.0),
        ([1], (1,)),
        ([1], [1, 2]),
        ({"a": 1, "b": 2}, {"b": 2, "a": 1}),
        ({"a": [1]}, {"a": [2]}),
        (
            datetime.datetime(2024, 1, 15, 12, tzinfo=datetime.UTC),
            datetime.datetime(2024, 1, 15, 13, tzinfo=datetime.timezone(_HOUR)),
        ),
        (yamlrocks.YAMLRocksTag("!a", 1), yamlrocks.YAMLRocksTag("!b", 1)),
        (yamlrocks.YAMLRocksTag("!a", 1), yamlrocks.YAMLRocksTag("!a", 2)),
    ],
)
def test_data_compares_strictly(load_paths, left, right):
    """Values that only ``==`` calls equal, or that differ deeper down, are not the same data."""
    assert not load_paths.same_data(left, right)
    assert load_paths.same_data(left, left)
