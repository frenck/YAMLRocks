"""Whether this system can tell where an open file is.

An include is checked by the file it opened as well as by its path. Linux,
macOS and Windows can tell where an open file is; on Linux that reads the
file's link under ``/proc/self/fd``. On another platform, and where that link
cannot be read, a load keeps to the check of the path, which is the documented
fallback. A test of the opened-file check has nothing to assert there.
"""

from __future__ import annotations

import os
import sys

import pytest


def can_be_located() -> bool:
    """Whether the place of an open file can be asked for, as the loader asks."""
    if sys.platform in ("darwin", "win32"):
        return True
    if sys.platform != "linux":
        return False

    with open(os.devnull, "rb") as file:
        try:
            os.readlink(f"/proc/self/fd/{file.fileno()}")
        except (FileNotFoundError, PermissionError):
            return False
    return True


def skip_unless_located() -> None:
    """Skip the running test where an open file cannot be located."""
    if not can_be_located():
        pytest.skip("this system cannot tell where an open file is")
