"""Compare values nested up to the parser's limit of 1,000 levels.

Python compares nested collections by recursing in C, and how deep it goes
differs per version and platform. CPython 3.13 on Windows ARM64 stops at 1,000
levels, so there ``==`` raises a ``RecursionError`` on two values YAMLRocks
reads fine.
"""

from __future__ import annotations

from typing import Any


def equal(left: Any, right: Any) -> bool:
    """Whether two values read from YAML are equal, at any depth.

    Like ``==``, except that mappings must also hold their keys in the same
    order: looking a key up would compare it with ``==`` again.
    """
    pending = [(left, right)]
    while pending:
        left, right = pending.pop()

        if _both(dict, left, right):
            left, right = list(left.items()), list(right.items())

        if _both(list, left, right) or _both(tuple, left, right):
            if len(left) != len(right):
                return False
            pending.extend(zip(left, right, strict=True))
        elif left != right:
            return False

    return True


def _both(kind: type, left: Any, right: Any) -> bool:
    return isinstance(left, kind) and isinstance(right, kind)
