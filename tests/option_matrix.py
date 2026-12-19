"""Helpers for the option matrix in ``features/test_option_matrix.py``.

Nothing here knows about a particular flag. The spec, the inputs and the markers
stay in the test file; this holds the plumbing they share: collecting what the
`yamlrocks` logger says, undoing annotated types, checking that a load has the
types of the path it took, and building output markers from regexes.
"""

from __future__ import annotations

import contextlib
import logging
import re
from collections.abc import Callable, Iterator

import yamlrocks

ANNOTATED_TYPES = {
    dict: yamlrocks.YAMLRocksAnnotatedDict,
    list: yamlrocks.YAMLRocksAnnotatedList,
    str: yamlrocks.YAMLRocksAnnotatedStr,
}


class _Collect(logging.Handler):
    """A logging handler that keeps every message it sees."""

    def __init__(self) -> None:
        super().__init__(logging.DEBUG)
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


@contextlib.contextmanager
def logged() -> Iterator[list[str]]:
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


def plain(value: object) -> object:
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


def misannotated(value: object, annotated: bool) -> object:
    """The first mapping, sequence, string or key in `value` of the wrong kind, or None.

    Annotated, every one of them carries its location, keys included. Plain,
    none of them is a subclass. A tag object and a scalar of another type are
    left alone: annotation does not reach them.
    """
    if isinstance(value, yamlrocks.YAMLRocksTag):
        return None

    for base, annotated_type in ANNOTATED_TYPES.items():
        if isinstance(value, base):
            if type(value) is not (annotated_type if annotated else base):
                return value
            break

    if isinstance(value, dict):
        children = [child for pair in value.items() for child in pair]
    elif isinstance(value, list):
        children = list(value)
    else:
        return None

    for child in children:
        wrong = misannotated(child, annotated)
        if wrong is not None:
            return wrong

    return None


def field(key: bytes, value: bytes) -> bytes:
    """A regex for `key` set to `value`, in YAML or JSON, quoted or not."""
    return rb'"?' + key + rb'"?:\s*["\']?' + value


def output_marker(*present: bytes, absent: tuple[bytes, ...] = ()) -> Callable:
    """A check that output matches every `present` regex and no `absent` one."""

    def check(output: bytes) -> bool:
        found = all(re.search(p, output, re.DOTALL) for p in present)
        return found and not any(re.search(p, output, re.DOTALL) for p in absent)

    return check
