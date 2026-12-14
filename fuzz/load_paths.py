"""Load one input through every path and compare what they read.

Runs inside the ``load_paths`` fuzz target, which calls ``check`` with each
input and reports any exception it raises as a finding.

Six known differences are left out, so a finding is a new one:

* a round-trip document resolves no custom tags and rejects no complex keys, so
  it is not compared under the options for those;
* a load with secrets on rejects a ``!secret`` it cannot find, or that is in a
  mapping key, where the others ignore the tag;
* under ``OPT_PYYAML_COMPAT``, ``loads`` rejects a stream at its second document,
  where ``loads_all`` reads on;
* an integer with more digits than Python converts fails the load that builds
  it, so one in a later document fails ``loads_all`` and not ``loads``;
* under ``OPT_PASSTHROUGH_TAG`` two equal tagged keys, repeated through an alias
  or a merge, are one entry on some paths and two on others, so a mapping with a
  tagged key is not compared;
* under ``OPT_DUPLICATE_KEYS_ERROR`` the position of a repeated key, or which of
  two errors comes first, can differ, so only the rejection itself is compared.
"""

from __future__ import annotations

import datetime
import os
import zlib
from collections.abc import Callable
from typing import Any

import yamlrocks

OPTIONS = [
    0,
    yamlrocks.OPT_TIMESTAMPS,
    yamlrocks.OPT_YAML_1_1,
    yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_TIMESTAMPS,
    yamlrocks.OPT_PYYAML_COMPAT,
    yamlrocks.OPT_PASSTHROUGH_TAG,
    yamlrocks.OPT_REJECT_COMPLEX_KEYS,
    yamlrocks.OPT_DUPLICATE_KEYS_ERROR,
]
NOT_IN_ROUND_TRIP = yamlrocks.OPT_PASSTHROUGH_TAG | yamlrocks.OPT_REJECT_COMPLEX_KEYS

SECOND_DOCUMENT = "expected a single document in the stream"


class Rejected:
    """A load that raised."""

    def __init__(self, error: Exception) -> None:
        self.error = error

    def __repr__(self) -> str:
        return f"{type(self.error).__name__}: {self.error}"


def check(text: str) -> None:
    """Raise when two ways to load ``text`` disagree."""
    # One option set per input keeps the target fast. Picked by the input, so a
    # finding fails again on its own.
    option = OPTIONS[zlib.crc32(text.encode()) % len(OPTIONS)]

    def compare(path: str, got: Any, expected: Any, *, message: bool = True) -> None:
        if not same_outcome(got, expected, message=message):
            raise AssertionError(
                f"{path} disagrees under option {option}\n"
                f"  input:    {text!r}\n"
                f"  got:      {got!r}\n"
                f"  expected: {expected!r}"
            )

    same_message = option != yamlrocks.OPT_DUPLICATE_KEYS_ERROR

    def loads(mode: int = 0, include_dir: str | None = None) -> Any:
        return outcome(
            lambda: yamlrocks.loads(text, option=option | mode, include_dir=include_dir)
        )

    def loads_all(mode: int = 0) -> Any:
        return outcome(lambda: yamlrocks.loads_all(text, option=option | mode))

    def round_trip() -> list[Any]:
        mode = option | yamlrocks.OPT_ROUND_TRIP
        return [doc.to_dict() for doc in yamlrocks.loads_all(text, option=mode)]

    plain = loads()
    annotated = loads(yamlrocks.OPT_ANNOTATED)
    compare("annotated loads", annotated, plain, message=same_message)

    # Never a directory, so a `secrets.yaml` nearby cannot resolve a secret.
    secrets = loads(yamlrocks.OPT_SECRETS, include_dir=os.devnull)
    if not rejects_a_secret(secrets):
        compare("loads with secrets", secrets, plain, message=False)

    stream = loads_all()
    annotated = loads_all(yamlrocks.OPT_ANNOTATED)
    compare("annotated loads_all", annotated, stream, message=same_message)

    if not option & NOT_IN_ROUND_TRIP:
        compare("round-trip loads_all", outcome(round_trip), stream, message=False)

    one_document = option == yamlrocks.OPT_PYYAML_COMPAT
    if isinstance(stream, Rejected):
        if is_too_long_an_integer(stream) and not isinstance(plain, Rejected):
            return
        compare("loads_all", stream, plain, message=not one_document)
    elif not one_document or len(stream) < 2:
        compare("the first of loads_all", stream[0] if stream else None, plain)
    elif not rejects_a_second_document(plain):
        compare("loads", plain, Rejected(ValueError(SECOND_DOCUMENT)))


def outcome(load: Callable[[], Any]) -> Any:
    """What ``load`` returns, or the error it rejects the input with."""
    try:
        return load()
    except (yamlrocks.YAMLRocksError, ValueError) as error:
        return Rejected(error)


def is_too_long_an_integer(loaded: Any) -> bool:
    """Whether a load failed on an integer past Python's limit on digits."""
    # Python's own error, the one every load raises for it.
    return isinstance(loaded, Rejected) and type(loaded.error) is ValueError


def rejects_a_second_document(loaded: Any) -> bool:
    """Whether a load rejected the input for holding more than one document."""
    return isinstance(loaded, Rejected) and SECOND_DOCUMENT in str(loaded.error)


def rejects_a_secret(loaded: Any) -> bool:
    """Whether a load with secrets on rejected the input over a ``!secret``."""
    # The second is raised for one in a mapping key. Includes are off, so nothing
    # else raises it.
    errors = (yamlrocks.YAMLRocksSecretError, yamlrocks.YAMLRocksIncludeError)
    return isinstance(loaded, Rejected) and isinstance(loaded.error, errors)


def same_outcome(got: Any, expected: Any, *, message: bool) -> bool:
    """Whether both were rejected, with the same error if ``message``, or read the same data."""
    if isinstance(got, Rejected) and isinstance(expected, Rejected):
        return not message or str(got.error) == str(expected.error)
    if isinstance(got, Rejected) or isinstance(expected, Rejected):
        return False
    return same_data(got, expected)


def same_data(left: Any, right: Any) -> bool:
    """Whether two values hold the same data, types and key order included.

    Does not recurse, as the data can nest deeper than Python compares.
    """
    pending = [(left, right)]
    while pending:
        left, right = pending.pop()
        kind = plain_type(left)
        if kind is not plain_type(right):
            return False

        if kind is dict:
            if has_a_tagged_key(left) and has_a_tagged_key(right):
                continue

            left, right = list(left.items()), list(right.items())

        if kind in (dict, list, tuple):
            if len(left) != len(right):
                return False
            pending.extend(zip(left, right, strict=True))
        elif kind is yamlrocks.YAMLRocksTag:
            if left.tag != right.tag:
                return False
            pending.append((left.value, right.value))
        elif kind is float:
            # A NaN equals itself here, and -0.0 is not 0.0.
            if float.__repr__(left) != float.__repr__(right):
                return False
        elif isinstance(left, datetime.date):
            # Two datetimes are equal when they name the same moment, also when
            # their offsets differ.
            if left.isoformat() != right.isoformat():
                return False
        elif left != right:
            return False

    return True


def has_a_tagged_key(mapping: dict[Any, Any]) -> bool:
    """Whether a key of ``mapping`` is, or holds, a ``YAMLRocksTag``."""
    pending = list(mapping)
    while pending:
        key = pending.pop()
        if isinstance(key, yamlrocks.YAMLRocksTag):
            return True
        if isinstance(key, tuple):
            pending.extend(key)
    return False


def plain_type(value: Any) -> type:
    """The builtin type of a value, for an annotated one too."""
    for kind in (bool, int, float, str, dict, list, tuple):
        if isinstance(value, kind):
            return kind
    return type(value)
