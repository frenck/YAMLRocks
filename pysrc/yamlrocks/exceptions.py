"""The YAMLRocks exception hierarchy.

Every error YAMLRocks raises derives from :class:`YAMLRocksError`, which carries a
human-readable ``message`` plus the source location (``file``, ``line``,
``column``) whenever it is known. The category errors also subclass a builtin,
so existing ``except ValueError`` (reading, options) and ``except TypeError``
(writing) handlers keep working:

* :class:`YAMLRocksDecodeError` (also a :class:`ValueError`) for anything that goes
  wrong while reading YAML, with a fine-grained subtree for parsing, schema
  validation, includes, secrets, and environment variables;
* :class:`YAMLRocksEncodeError` (also a :class:`TypeError`) for anything that goes
  wrong while writing it;
* :class:`YAMLRocksOptionError` (also a :class:`ValueError`) for an ``option``
  value that is not a combination of ``OPT_*`` flags.

The classes are defined here, in Python, rather than in the Rust extension: the
hierarchy needs multiple inheritance (a common base *and* the builtin) and a few
structured attributes, both of which are far cleaner to express here. The Rust
core imports these classes and raises them with the attributes populated.
"""

from __future__ import annotations

__all__ = [
    "YAMLRocksCircularIncludeError",
    "YAMLRocksComplexKeyError",
    "YAMLRocksDecodeError",
    "YAMLRocksDuplicateKeyError",
    "YAMLRocksEncodeError",
    "YAMLRocksEnvVarError",
    "YAMLRocksError",
    "YAMLRocksIncludeConfinementError",
    "YAMLRocksIncludeDepthError",
    "YAMLRocksIncludeError",
    "YAMLRocksIncludeNotFoundError",
    "YAMLRocksOptionError",
    "YAMLRocksParseError",
    "YAMLRocksSchemaError",
    "YAMLRocksSecretError",
    "YAMLRocksSecretNotFoundError",
    "YAMLRocksUnserializableError",
]


class YAMLRocksError(Exception):
    """Base class for every error raised by YAMLRocks.

    Carries the human-readable ``message`` and, when known, the source location
    the error points at: ``file`` (path or ``None`` for in-memory input),
    ``line`` and ``column`` (1-based, or ``None`` when not applicable). A line
    is always one of ``file``, never of another file.

    ``message`` is the text alone. ``str()`` adds the location to it: ``in
    "<file>", line N, column M`` as PyYAML writes it, or ``at line N, column M``
    when no file is known.
    """

    message: str
    file: str | None
    line: int | None
    column: int | None

    def __init__(
        self,
        message: str,
        *,
        file: str | None = None,
        line: int | None = None,
        column: int | None = None,
    ) -> None:
        super().__init__(message)
        self.message = message
        self.file = file
        self.line = line
        self.column = column

    def __str__(self) -> str:
        return self.message + self._location()

    # Rendered on demand rather than put in the message, because the core
    # fills in the root file's name last, once the error is made.
    def _location(self) -> str:
        """The location as it follows the message, or nothing when unknown."""
        position = _position(self.line, self.column)
        if self.file is None:
            return f" at {position}" if position else ""

        return f' in "{_shown_path(self.file)}"' + (f", {position}" if position else "")


def _position(line: int | None, column: int | None) -> str:
    """Render a line and column the way both forms of the location do."""
    if line is None:
        return ""
    return f"line {line}" if column is None else f"line {line}, column {column}"


# What the core escapes in the text of a message (see `src/display.rs`). The
# file is rendered here, and the YAML can name it, so the same goes for its path.
_UNSAFE = [
    *range(0x20),
    *range(0x7F, 0xA0),
    0x61C,
    0x200E,
    0x200F,
    *range(0x2028, 0x202F),
    *range(0x2066, 0x206A),
    0xFFFE,
    0xFFFF,
    # A file name that is not UTF-8 holds its odd bytes as lone surrogates,
    # which a stream can write back as those bytes. Rust never sees one.
    *range(0xD800, 0xE000),
]
_ESCAPES = {
    code: f"\\x{code:02x}" if code < 0x100 else f"\\u{code:04x}" for code in _UNSAFE
}
_ESCAPES |= {0: r"\0", 9: r"\t", 10: r"\n", 13: r"\r", 0x1B: r"\e"}
_MAX_PATH_CHARS = 1000


def _shown_path(path: str) -> str:
    """Escape what is not safe to show in ``path``, and cut a huge one off."""
    # `file` is a plain attribute, so a caller may have put a `Path` there.
    text = str(path)

    # The room is counted in the characters shown, as the core does, so a
    # path of escapes alone stays as short. An escape is never cut in half.
    shown: list[str] = []
    room = _MAX_PATH_CHARS
    for char in text[: _MAX_PATH_CHARS + 1]:
        piece = _ESCAPES.get(ord(char), char)
        if len(piece) > room:
            return "".join(shown) + "..."

        room -= len(piece)
        shown.append(piece)

    return "".join(shown)


# -- Reading YAML ------------------------------------------------------------


class YAMLRocksDecodeError(YAMLRocksError, ValueError):
    """Raised when YAML cannot be read: parsed, resolved, or validated.

    Also a :class:`ValueError`, so ``except ValueError`` keeps catching it.

    ``include_stack`` holds the include directives that lead to ``file``, as
    ``(file, line)`` pairs, outermost first. Each pair is where a directive is
    written, so the file is ``None`` for one in in-memory input. It is filled
    in for an error found while includes, secrets and environment variables
    resolve, and empty for any other, also when ``file`` is an included one.

    An error about ``file`` as a whole (it is missing, or includes itself) has
    no ``line``. The place to fix is then the last pair of ``include_stack``.
    """

    include_stack: list[tuple[str | None, int]]

    def __init__(
        self,
        message: str,
        *,
        file: str | None = None,
        line: int | None = None,
        column: int | None = None,
        include_stack: list[tuple[str | None, int]] | None = None,
    ) -> None:
        super().__init__(message, file=file, line=line, column=column)
        self.include_stack = include_stack if include_stack is not None else []

    def _location(self) -> str:
        """The location, followed by the include directives that lead to it."""
        directives = [
            f"\n  included from {_position(line, None)}"
            if file is None
            else f'\n  included from "{_shown_path(file)}", {_position(line, None)}'
            for file, line in reversed(self.include_stack)
        ]

        # The message names a target that is wrong as a whole. The directive
        # that asks for it is the place to look, not the target.
        is_about_target = self.line is None and bool(directives)
        location = "" if is_about_target else super()._location()
        return location + "".join(directives)


class YAMLRocksParseError(YAMLRocksDecodeError):
    """The input is not well-formed YAML (a scanner or parser error)."""


class YAMLRocksDuplicateKeyError(YAMLRocksDecodeError):
    """A mapping contains a duplicate key while ``OPT_DUPLICATE_KEYS_ERROR`` is set."""


class YAMLRocksComplexKeyError(YAMLRocksDecodeError):
    """A collection (mapping or sequence) is used as a mapping key while
    ``OPT_REJECT_COMPLEX_KEYS`` is set.

    Such a key is valid YAML and is converted to a hashable Python value
    (``tuple``/``frozenset``) by default; this is raised only when a consumer
    opts into rejecting it instead. ``file``/``line``/``column`` point at the
    offending key. The most common trigger is an unquoted whole-value template
    such as ``state: {{ states('sensor.x') }}``, which YAML reads as a mapping
    used as a key.
    """


class YAMLRocksSchemaError(YAMLRocksDecodeError):
    """A document failed JSON Schema validation.

    ``schema_path`` is the JSON-path of the failing node within the document.
    """

    schema_path: str | None

    def __init__(
        self,
        message: str,
        *,
        file: str | None = None,
        line: int | None = None,
        column: int | None = None,
        include_stack: list[tuple[str | None, int]] | None = None,
        schema_path: str | None = None,
    ) -> None:
        super().__init__(
            message, file=file, line=line, column=column, include_stack=include_stack
        )
        self.schema_path = schema_path

    def _location(self) -> str:
        """The location, set apart from the path that ends the message."""
        position = _position(self.line, self.column)
        if self.file is None and position:
            return f" ({position})"
        return super()._location()


class YAMLRocksIncludeError(YAMLRocksDecodeError):
    """Base for failures resolving the ``!include`` family.

    A bad directive (no argument, a target outside the include directory) is
    located like any other error. An error about what a directive leads to
    carries that target as ``file``, without a ``line``: the directive is the
    last pair of ``include_stack``.
    """


class YAMLRocksIncludeNotFoundError(YAMLRocksIncludeError):
    """An included file or directory does not exist or cannot be read.

    ``file`` is the one that is missing. The directive that asks for it is the
    last pair of ``include_stack``.
    """


class YAMLRocksCircularIncludeError(YAMLRocksIncludeError):
    """An include refers back to a file already in the include chain."""


class YAMLRocksIncludeDepthError(YAMLRocksIncludeError):
    """An include chain is too deep, or a load expands too many files or nodes."""


class YAMLRocksIncludeConfinementError(YAMLRocksIncludeError):
    """An include resolves to a path outside the configured include directory.

    Also raised by a write-back when an included file would now land outside it.
    """


class YAMLRocksSecretError(YAMLRocksDecodeError):
    """Base for ``!secret`` resolution failures."""


class YAMLRocksSecretNotFoundError(YAMLRocksSecretError):
    """A requested secret is not defined in any ``secrets.yaml``."""


class YAMLRocksEnvVarError(YAMLRocksDecodeError):
    """An ``!env_var`` references an undefined variable and gives no default."""


# -- Writing YAML ------------------------------------------------------------


class YAMLRocksEncodeError(YAMLRocksError, TypeError):
    """Raised when a Python value cannot be written as YAML.

    Also a :class:`TypeError`, so ``except TypeError`` keeps catching it.
    """


class YAMLRocksUnserializableError(YAMLRocksEncodeError):
    """A value has no YAML representation and no ``default`` could convert it."""


# -- Options -----------------------------------------------------------------


class YAMLRocksOptionError(YAMLRocksError, ValueError):
    """Raised when an ``option`` value is not a combination of ``OPT_*`` flags.

    That is a value with a bit no flag uses, or one that is negative or does
    not fit in 64 bits. Also a :class:`ValueError`, so ``except ValueError``
    keeps catching it.
    """
