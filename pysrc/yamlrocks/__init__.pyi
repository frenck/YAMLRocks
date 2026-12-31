"""Type stubs for YAMLRocks."""

import os
from collections.abc import Callable, Iterable, Iterator, Sequence
from datetime import date
from typing import Any, Literal, Protocol, SupportsFloat, SupportsIndex, overload

# The exception hierarchy is defined (and typed) in yamlrocks.exceptions; re-export
# it here so `yamlrocks.YAMLRocks*Error` resolves through the package.
from yamlrocks.exceptions import (
    YAMLRocksCircularIncludeError as YAMLRocksCircularIncludeError,
)
from yamlrocks.exceptions import (
    YAMLRocksComplexKeyError as YAMLRocksComplexKeyError,
)
from yamlrocks.exceptions import (
    YAMLRocksDecodeError as YAMLRocksDecodeError,
)
from yamlrocks.exceptions import (
    YAMLRocksDuplicateKeyError as YAMLRocksDuplicateKeyError,
)
from yamlrocks.exceptions import (
    YAMLRocksEncodeError as YAMLRocksEncodeError,
)
from yamlrocks.exceptions import (
    YAMLRocksEnvVarError as YAMLRocksEnvVarError,
)
from yamlrocks.exceptions import (
    YAMLRocksError as YAMLRocksError,
)
from yamlrocks.exceptions import (
    YAMLRocksIncludeConfinementError as YAMLRocksIncludeConfinementError,
)
from yamlrocks.exceptions import (
    YAMLRocksIncludeDepthError as YAMLRocksIncludeDepthError,
)
from yamlrocks.exceptions import (
    YAMLRocksIncludeError as YAMLRocksIncludeError,
)
from yamlrocks.exceptions import (
    YAMLRocksIncludeNotFoundError as YAMLRocksIncludeNotFoundError,
)
from yamlrocks.exceptions import YAMLRocksOptionError as YAMLRocksOptionError
from yamlrocks.exceptions import (
    YAMLRocksParseError as YAMLRocksParseError,
)
from yamlrocks.exceptions import (
    YAMLRocksSchemaError as YAMLRocksSchemaError,
)
from yamlrocks.exceptions import (
    YAMLRocksSecretError as YAMLRocksSecretError,
)
from yamlrocks.exceptions import (
    YAMLRocksSecretNotFoundError as YAMLRocksSecretNotFoundError,
)
from yamlrocks.exceptions import (
    YAMLRocksUnserializableError as YAMLRocksUnserializableError,
)

class _Readable(Protocol):
    """A file-like object opened for reading text or bytes."""

    def read(self, /) -> str | bytes: ...

class _Writable(Protocol):
    """A file-like object opened for writing text or bytes."""

    def write(self, data: Any, /) -> Any: ...

_Source = str | bytes | os.PathLike[str] | os.PathLike[bytes] | _Readable

# Schema and YAML version. On reading, selects how scalars resolve; on dumping,
# OPT_YAML_1_1 quotes the scalars only strict 1.1 reads as non-strings (bare
# `y`/`n`, sexagesimal) so the output re-reads identically under YAML 1.1.
# Both 1.1 flags also quote a bare `=`, and a string with a `?` in flow style,
# which PyYAML refuses to load. They write a `date` or `datetime` plain, and
# quote a string that looks like one.
OPT_YAML_1_1: int
OPT_PYYAML_COMPAT: int
OPT_UPGRADE_1_1: int
OPT_YAML_1_1_WARN: int
# Reading: result shape.
OPT_ROUND_TRIP: int
OPT_ANNOTATED: int
OPT_ANNOTATE_NUMBERS: int
# Reading: includes.
OPT_INCLUDES: int
OPT_INCLUDE_DIR_RECURSIVE: int
# Reading: config tags (secrets and environment variables).
OPT_SECRETS: int
OPT_ENV_VAR: int
OPT_SECRET_NOT_FOUND_WARN: int
OPT_ENV_VAR_NOT_FOUND_WARN: int
# Reading: tags and keys.
OPT_PASSTHROUGH_TAG: int
OPT_DUPLICATE_KEYS_ERROR: int
OPT_DUPLICATE_KEYS_WARN: int
OPT_REJECT_COMPLEX_KEYS: int
# Writing: layout.
OPT_INDENT_2: int
OPT_INDENT_4: int
OPT_INDENTLESS_SEQUENCES: int
OPT_FLOW_STYLE: int
OPT_SORT_KEYS: int
OPT_EXPLICIT_START: int
OPT_EXPLICIT_END: int
# Writing: scalar style.
OPT_SINGLE_QUOTES: int
OPT_NULL_AS_KEYWORD: int
OPT_NULL_AS_TILDE: int
# Writing: type serialization.
OPT_SERIALIZE_NUMPY: int
OPT_PASSTHROUGH_DATETIME: int
OPT_PASSTHROUGH_DATACLASS: int
OPT_OMIT_MICROSECONDS: int
OPT_NAIVE_UTC: int
OPT_UTC_Z: int
OPT_TIMESTAMPS: int

#: A key ``insert`` or an assignment can add: anything with ``__index__`` is an
#: integer, anything with ``__float__`` a float. A ``date`` needs a document
#: loaded under ``OPT_TIMESTAMPS``. A collection key is never new: a ``tuple``
#: cannot be added.
type _NewKey = str | SupportsIndex | SupportsFloat | date | None
#: A key as a mapping reads it, to name one of its entries by: a ``tuple`` for
#: a collection key, a ``date`` for a timestamp under ``OPT_TIMESTAMPS``.
type _Key = str | int | float | tuple[Any, ...] | date | None

class YAMLRocksDocumentView:
    """A live proxy onto a nested mapping/sequence of a ``YAMLRocksDocument``.

    Reads and writes navigate the underlying AST, so edits are retained and
    reflected by ``YAMLRocksDocument.to_yaml`` and the ``dump_includes`` family.

    Reads follow aliases and merge keys (``<<``) the way ``to_dict()`` does. A
    write through an alias, or into a value a merge key brings in, raises
    ``ValueError``: it would change the shared definition. Assigning a key a
    mapping only has through a merge key adds an override to that mapping;
    deleting one raises ``ValueError``. Assigning a ``!secret`` or ``!env_var``
    the value it already resolved to keeps the directive, also under the same
    key or index of a mapping or list assigned as a whole; a different value
    replaces it. A number, bool, null, date or quoted string assigned the value
    it already has keeps its text (``0x1F``) by the same rules, and another
    string over a quoted one keeps the quotes that can hold it. An edit inside
    the content of a ``!secret`` keeps the directive and goes to the
    ``secrets.yaml`` it was read from.

    Assigning a view, a ``YAMLRocksNode`` or a ``YAMLRocksDocument``, also inside
    a list or dict, writes an independent copy of it with its comments, tags,
    quotes and number text. An alias whose anchor does not apply at the new place
    is written out, and an anchor inside the copy is dropped. A directive stays
    one, or raises ``YAMLRocksIncludeError`` where it would not read the same.

    Iterating a mapping view yields its keys, a sequence view its items, and a
    negative index counts from the end, as for a ``list``.
    """

    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[Any]: ...
    def __getitem__(self, key: _Key | SupportsIndex) -> Any: ...
    def __setitem__(self, key: _Key | _NewKey, value: Any) -> None: ...
    def __delitem__(self, key: _Key | SupportsIndex) -> None: ...
    def __contains__(self, key: _Key) -> bool: ...
    def get(self, key: _Key | SupportsIndex, default: Any = None) -> Any: ...
    def append(self, value: Any) -> None:
        """Add ``value`` as the last item of the sequence.

        The value is converted as ``view[i] = value`` converts it. Raises
        ``TypeError`` on a mapping.
        """

    @overload
    def insert(self, index: SupportsIndex, value: Any, /) -> None:
        """Add ``value`` before the item at ``index``, as ``list.insert`` does.

        An index past either end inserts at that end.
        """

    @overload
    def insert(
        self,
        key: _NewKey,
        value: Any,
        /,
        *,
        before: _Key,
    ) -> None:
        """Add ``key`` to the mapping, right above the entry of ``before``.

        Raises ``KeyError`` when the mapping has no entry ``before`` of its own
        (a key only a merge key brings in has none), ``ValueError`` when it has
        ``key`` already, and ``TypeError`` on a sequence.
        """

    @overload
    def insert(
        self,
        key: _NewKey,
        value: Any,
        /,
        *,
        after: _Key,
    ) -> None:
        """Add ``key`` to the mapping, right below the entry of ``after``.

        Raises ``KeyError`` when the mapping has no entry ``after`` of its own
        (a key only a merge key brings in has none), ``ValueError`` when it has
        ``key`` already, and ``TypeError`` on a sequence.
        """

    def extend(self, values: Iterable[Any] | YAMLRocksNode) -> None:
        """Append every value of ``values``; when one cannot be converted, none is added.

        The items of a sequence view, cursor or document are copied with their
        comments and quotes.
        """

    def pop(self, index: SupportsIndex = -1, /) -> Any:
        """Remove the item at ``index`` (the last by default) and return it as data.

        Raises ``IndexError`` when the sequence is empty or ``index`` is out of
        range, as ``list.pop`` does. A handle on the item goes stale.
        """

    def keys(self) -> list[Any]: ...
    def values(self) -> list[Any]: ...
    def items(self) -> list[tuple[Any, Any]]: ...
    def unwrap(self) -> Any: ...
    def to_dict(self) -> Any: ...
    def walk(self) -> list[tuple[tuple[Any, ...], Any]]: ...
    def range(self) -> tuple[int, int, int, int]: ...
    def to_yaml(self) -> bytes: ...
    @property
    def node(self) -> YAMLRocksNode: ...

class YAMLRocksNode:
    """A metadata-bearing handle onto a single node of a ``YAMLRocksDocument``.

    Unlike item access, indexing a ``YAMLRocksNode`` always returns another ``YAMLRocksNode``
    (scalars included), so comments, source location, style, anchor, and tag are
    reachable for any node. Obtain the root cursor with ``YAMLRocksDocument.node``.

    Indexing follows aliases, and a change through the cursor lands in the
    anchored definition. It reads keys a merge key (``<<``) brings in too, but a
    cursor reached that way refuses every change with ``ValueError``.

    Assigned as a value, a cursor writes a copy of its node, a scalar included
    (see ``YAMLRocksDocumentView``).
    """

    value: Any
    comment: str | None
    comment_before: str | None
    comment_after: str | None
    anchor: str | None
    tag: str | None
    @property
    def key(self) -> YAMLRocksNode | None: ...
    @property
    def line(self) -> int: ...
    @property
    def column(self) -> int: ...
    def range(self) -> tuple[int, int, int, int]: ...
    @property
    def offset(self) -> int: ...
    @property
    def end_offset(self) -> int: ...
    @property
    def char_offset(self) -> int: ...
    @property
    def end_char_offset(self) -> int: ...
    @property
    def file(self) -> str | None: ...
    @property
    def style(self) -> str: ...
    @style.setter
    def style(self, value: _NodeStyle) -> None: ...
    @property
    def source_tag(self) -> str | None: ...
    @property
    def source_target(self) -> str | None: ...
    @property
    def is_secret(self) -> bool: ...
    @property
    def is_env_var(self) -> bool: ...
    @property
    def is_include(self) -> bool: ...
    @property
    def is_alias(self) -> bool: ...
    @property
    def target(self) -> YAMLRocksNode | None: ...
    @property
    def aliases(self) -> list[YAMLRocksNode]: ...
    def detach(self) -> YAMLRocksNode: ...
    def make_alias(self, name: str) -> None: ...
    def __getitem__(self, key: _Key | SupportsIndex) -> YAMLRocksNode: ...
    def __contains__(self, key: _Key) -> bool: ...

class YAMLRocksTreeNode:
    """Immutable bulk snapshot: typed scalar, tuple of children/pairs, or alias name."""

    @property
    def kind(self) -> str: ...
    @property
    def value(self) -> Any: ...
    @property
    def style(self) -> str: ...
    @property
    def tag(self) -> str | None: ...
    @property
    def anchor(self) -> str | None: ...
    @property
    def comment(self) -> str | None: ...
    @property
    def comment_before(self) -> str | None: ...
    @property
    def comment_after(self) -> str | None: ...
    @property
    def is_merge_key(self) -> bool: ...
    @property
    def line(self) -> int: ...
    @property
    def column(self) -> int: ...
    def range(self) -> tuple[int, int, int, int]: ...
    @property
    def offset(self) -> int: ...
    @property
    def end_offset(self) -> int: ...
    @property
    def char_offset(self) -> int: ...
    @property
    def end_char_offset(self) -> int: ...
    @property
    def file(self) -> str | None: ...

class YAMLRocksDocument:
    """A structure-preserving document, from ``loads(..., OPT_ROUND_TRIP)``.

    Item access, ``len``, iteration, ``keys``, ``values``, and ``items`` follow
    aliases and merge keys (``<<``) the way ``to_dict()`` does, and a nested
    mapping or sequence reads as a ``YAMLRocksDocumentView``. Writes follow the
    rules a view has. A stream of several documents is a list of them: an
    ``int`` (negative ones too) picks a document.
    """

    origin: str | None
    @property
    def explicit_start(self) -> bool: ...
    def to_tree(self) -> YAMLRocksTreeNode | None: ...
    def __len__(self) -> int: ...
    def __iter__(self) -> Iterator[Any]: ...
    def __getitem__(self, key: _Key | SupportsIndex) -> Any: ...
    def __setitem__(self, key: _Key | _NewKey, value: Any) -> None: ...
    def __delitem__(self, key: _Key | SupportsIndex) -> None: ...
    def __contains__(self, key: _Key) -> bool: ...
    def get(self, key: _Key | SupportsIndex, default: Any = None) -> Any: ...
    def append(self, value: Any) -> None:
        """Add ``value`` as the last item of the sequence.

        Only for a document of one sequence: a mapping, or a stream of several
        documents, raises ``TypeError``. The value is converted as
        ``doc[i] = value`` converts it.
        """

    @overload
    def insert(self, index: SupportsIndex, value: Any, /) -> None:
        """Add ``value`` before the item at ``index``, as ``list.insert`` does.

        An index past either end inserts at that end.
        """

    @overload
    def insert(
        self,
        key: _NewKey,
        value: Any,
        /,
        *,
        before: _Key,
    ) -> None:
        """Add ``key`` to the mapping, right above the entry of ``before``.

        Raises ``KeyError`` when the mapping has no entry ``before`` of its own
        (a key only a merge key brings in has none), ``ValueError`` when it has
        ``key`` already, and ``TypeError`` on a sequence.
        """

    @overload
    def insert(
        self,
        key: _NewKey,
        value: Any,
        /,
        *,
        after: _Key,
    ) -> None:
        """Add ``key`` to the mapping, right below the entry of ``after``.

        Raises ``KeyError`` when the mapping has no entry ``after`` of its own
        (a key only a merge key brings in has none), ``ValueError`` when it has
        ``key`` already, and ``TypeError`` on a sequence.
        """

    def extend(self, values: Iterable[Any] | YAMLRocksNode) -> None:
        """Append every value of ``values``; when one cannot be converted, none is added.

        The items of a sequence view, cursor or document are copied with their
        comments and quotes.
        """

    def pop(self, index: SupportsIndex = -1, /) -> Any:
        """Remove the item at ``index`` (the last by default) and return it as data.

        Raises ``IndexError`` when the sequence is empty or ``index`` is out of
        range, as ``list.pop`` does. A handle on the item goes stale.
        """

    def keys(self) -> list[Any]: ...
    def values(self) -> list[Any]: ...
    def items(self) -> list[tuple[Any, Any]]: ...
    def set_origin(self, path: str) -> None: ...
    def save(self, path: str | None = None) -> list[str]: ...
    def range(self) -> tuple[int, int, int, int]: ...
    def to_yaml(self) -> bytes: ...
    def to_dict(self) -> Any: ...
    def walk(self) -> list[tuple[tuple[Any, ...], Any]]: ...
    def locate(self, path: Sequence[str | int]) -> YAMLRocksNode | None: ...
    @property
    def node(self) -> YAMLRocksNode: ...
    @property
    def anchors(self) -> dict[str, list[YAMLRocksNode]]: ...

class _SourceTagProvenance:
    __config_file__: str | None
    __source_tag__: str | None
    __source_target__: str | None
    @property
    def is_secret(self) -> bool: ...
    @property
    def is_env_var(self) -> bool: ...
    @property
    def is_include(self) -> bool: ...

class YAMLRocksAnnotatedDict(dict[Any, Any]):
    __line__: int
    __column__: int
    __file__: str | None
    __config_file__: str | None
    __end_line__: int
    __end_column__: int
    __offset__: int
    __end_offset__: int
    __source_tag__: str | None
    __source_target__: str | None
    @property
    def is_secret(self) -> bool: ...
    @property
    def is_env_var(self) -> bool: ...
    @property
    def is_include(self) -> bool: ...

class YAMLRocksAnnotatedList(list[Any]):
    __line__: int
    __column__: int
    __file__: str | None
    __config_file__: str | None
    __end_line__: int
    __end_column__: int
    __offset__: int
    __end_offset__: int
    __source_tag__: str | None
    __source_target__: str | None
    @property
    def is_secret(self) -> bool: ...
    @property
    def is_env_var(self) -> bool: ...
    @property
    def is_include(self) -> bool: ...

class YAMLRocksAnnotatedStr(str, _SourceTagProvenance):
    __line__: int
    __column__: int
    __file__: str | None
    __end_line__: int
    __end_column__: int
    __offset__: int
    __end_offset__: int
    __style__: str
    def __new__(
        cls,
        value: str,
        line: int = ...,
        column: int = ...,
        config_file: str | None = ...,
        end_line: int = ...,
        end_column: int = ...,
        style: str = ...,
        source_tag: str | None = ...,
        source_target: str | None = ...,
        offset: int = ...,
        end_offset: int = ...,
    ) -> YAMLRocksAnnotatedStr: ...

class YAMLRocksAnnotatedInt(int, _SourceTagProvenance):
    __line__: int
    __column__: int
    __file__: str | None
    __end_line__: int
    __end_column__: int
    __offset__: int
    __end_offset__: int
    __style__: str
    def __new__(
        cls,
        value: int,
        line: int = ...,
        column: int = ...,
        config_file: str | None = ...,
        end_line: int = ...,
        end_column: int = ...,
        style: str = ...,
        source_tag: str | None = ...,
        source_target: str | None = ...,
        offset: int = ...,
        end_offset: int = ...,
    ) -> YAMLRocksAnnotatedInt: ...

class YAMLRocksAnnotatedFloat(float, _SourceTagProvenance):
    __line__: int
    __column__: int
    __file__: str | None
    __end_line__: int
    __end_column__: int
    __offset__: int
    __end_offset__: int
    __style__: str
    def __new__(
        cls,
        value: float,
        line: int = ...,
        column: int = ...,
        config_file: str | None = ...,
        end_line: int = ...,
        end_column: int = ...,
        style: str = ...,
        source_tag: str | None = ...,
        source_target: str | None = ...,
        offset: int = ...,
        end_offset: int = ...,
    ) -> YAMLRocksAnnotatedFloat: ...

class YAMLRocksTag:
    tag: str
    value: Any
    def __init__(self, tag: str, value: Any) -> None: ...

# Node descriptors returned by a ``dumps(represent=...)`` callback.
_Style = Literal["auto", "plain", "single", "double", "literal", "folded"]
# A node can also go back to an empty value, which a value object never is. The
# last two are for a mapping or a sequence.
_NodeStyle = Literal[
    "auto",
    "plain",
    "single",
    "double",
    "literal",
    "folded",
    "null",
    "block",
    "flow",
]

class YAMLRocksScalar:
    @property
    def comment(self) -> str | None: ...
    @property
    def comment_before(self) -> str | None: ...
    @property
    def comment_after(self) -> str | None: ...
    def __init__(
        self,
        value: str,
        *,
        tag: str | None = None,
        style: _Style = "auto",
        comment: str | None = None,
        comment_before: str | None = None,
        comment_after: str | None = None,
    ) -> None: ...
    @property
    def value(self) -> str: ...
    @property
    def tag(self) -> str | None: ...
    @property
    def style(self) -> _Style: ...

class YAMLRocksSequence:
    @property
    def comment(self) -> str | None: ...
    @property
    def comment_before(self) -> str | None: ...
    @property
    def comment_after(self) -> str | None: ...
    def __init__(
        self,
        items: Iterable[Any],
        *,
        tag: str | None = None,
        flow: bool | None = None,
        comment: str | None = None,
        comment_before: str | None = None,
        comment_after: str | None = None,
    ) -> None: ...
    @property
    def items(self) -> list[Any] | tuple[Any, ...]: ...
    @property
    def tag(self) -> str | None: ...
    @property
    def flow(self) -> bool | None: ...

class YAMLRocksMapping:
    @property
    def comment(self) -> str | None: ...
    @property
    def comment_before(self) -> str | None: ...
    @property
    def comment_after(self) -> str | None: ...
    def __init__(
        self,
        pairs: Iterable[tuple[Any, Any]],
        *,
        tag: str | None = None,
        flow: bool | None = None,
        comment: str | None = None,
        comment_before: str | None = None,
        comment_after: str | None = None,
    ) -> None: ...
    @property
    def pairs(self) -> list[tuple[Any, Any]] | tuple[tuple[Any, Any], ...]: ...
    @property
    def tag(self) -> str | None: ...
    @property
    def flow(self) -> bool | None: ...

_Node = YAMLRocksScalar | YAMLRocksSequence | YAMLRocksMapping

class YAMLRocksTags(dict[str, Callable[[Any], Any]]):
    def register(
        self,
        tag: str,
        func: Callable[[Any], Any] | None = ...,
    ) -> Callable[[Any], Any]: ...

def loads(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    option: int | None = None,
    include_dir: str | os.PathLike[str] | None = None,
    schema: Any | None = None,
    schema_resolver: Callable[[str], Any | None] | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
    root_path: str | os.PathLike[str] | None = None,
    on_missing_secret: Callable[[str, str | None, int], None] | None = None,
    on_missing_env_var: Callable[[str, str | None, int], None] | None = None,
) -> Any: ...
def load(
    source: _Source,
    /,
    *,
    option: int | None = None,
    include_dir: str | os.PathLike[str] | None = None,
    schema: Any | None = None,
    schema_resolver: Callable[[str], Any | None] | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
    on_missing_secret: Callable[[str, str | None, int], None] | None = None,
    on_missing_env_var: Callable[[str, str | None, int], None] | None = None,
) -> Any: ...
def schema_ref(
    data: bytes | bytearray | memoryview | str,
    /,
) -> str | None: ...
def yaml_version(
    data: bytes | bytearray | memoryview | str,
    /,
) -> str | None: ...
def load_all(
    source: _Source,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
def upgrade(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    preserve_comments: bool = True,
) -> bytes: ...
def dump(
    obj: Any,
    target: str | os.PathLike[str] | _Writable | None = None,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
    serializers: dict[type, Callable[[Any], Any]] | None = None,
    width: int | None = None,
    represent: Callable[[Any], _Node | None] | None = None,
) -> None: ...
def loads_all(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
def dumps(
    obj: Any,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
    serializers: dict[type, Callable[[Any], Any]] | None = None,
    width: int | None = None,
    represent: Callable[[Any], _Node | None] | None = None,
) -> bytes: ...
def to_json(
    obj: Any,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
) -> bytes: ...
async def async_loads(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    option: int | None = None,
    include_dir: str | os.PathLike[str] | None = None,
    schema: Any | None = None,
    schema_resolver: Callable[[str], Any | None] | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
    on_missing_secret: Callable[[str, str | None, int], None] | None = None,
    on_missing_env_var: Callable[[str, str | None, int], None] | None = None,
) -> Any: ...
async def async_load(
    source: _Source,
    /,
    *,
    option: int | None = None,
    include_dir: str | os.PathLike[str] | None = None,
    schema: Any | None = None,
    schema_resolver: Callable[[str], Any | None] | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
    on_missing_secret: Callable[[str, str | None, int], None] | None = None,
    on_missing_env_var: Callable[[str, str | None, int], None] | None = None,
) -> Any: ...
async def async_load_all(
    source: _Source,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
async def async_loads_all(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
async def async_dump(
    obj: Any,
    target: str | os.PathLike[str] | _Writable | None = None,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
    serializers: dict[type, Callable[[Any], Any]] | None = None,
    width: int | None = None,
    represent: Callable[[Any], _Node | None] | None = None,
) -> None: ...
def dump_includes(
    doc: YAMLRocksDocument,
    /,
    *,
    include_dir: str | os.PathLike[str] | None = None,
) -> None: ...
def dump_includes_map(
    doc: YAMLRocksDocument,
    /,
) -> dict[str, bytes]: ...
