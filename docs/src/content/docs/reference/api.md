---
title: API reference
description: Every public function, type, and exception in YAMLRocks, with signatures.
---

This is the complete public surface of `yamlrocks`: a small set of top-level
functions, integer [`OPT_*`
flags](/reference/options/) combined with `|`, and a `default` hook for types
that are not serializable out of the box. Reading parses YAML into native Python
objects; dumping returns `bytes`.

Every signature below is the real one. Arguments before the `/` are
positional-only and arguments after the `*` are keyword-only.

## Reading

### `loads`

```python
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
```

Parse the first YAML document from `data` and return native Python objects.
Empty input (or input that is only comments) returns `None`.

- `option`: a bitwise-OR of [`OPT_*` flags](/reference/options/).
- `include_dir`: base directory for `!include` resolution (with `OPT_INCLUDES`)
  and the `secrets.yaml` search (with `OPT_SECRETS`). It is also the boundary: nothing
  outside it is read. Either flag needs it: without `include_dir` they raise
  `TypeError`, and so does `include_dir` without either flag. There is no
  default, not even the current working directory; pass `include_dir="."` if
  that is what you mean.
- `root_path`: the on-disk path the in-memory `data` stands in for. Its nodes then
  report that path, and `!include` directives in it resolve relative to that
  file's own directory. Without it, includes resolve relative to `include_dir`.
- `schema`: a JSON Schema `dict` to [validate](/guides/schema-validation/)
  against, or the string `"auto"` to validate against the document's in-file
  `# yaml-language-server: $schema=...` reference (requires `schema_resolver`).
  A [mistake in the schema](/guides/schema-validation/#mistakes-in-the-schema)
  itself raises `ValueError`, or `TypeError` when it is no schema at all.
- `schema_resolver`: a callable `ref -> dict | None` used only with
  `schema="auto"`: it receives the declared reference and returns a schema
  `dict` (or `None` to skip validation). Passing it without `schema="auto"`
  raises `ValueError`. YAMLRocks never fetches the reference itself. See
  [in-file schema references](/guides/schema-validation/#in-file-schema-references).
- `tags`: a `{tag: func}` mapping (or a [`YAMLRocksTags`](#yamlrockstags) registry) resolving
  [custom tags](/guides/tags/) by name; `func` receives the inner value.
- `tag_handler`: a catch-all callback `(tag, value) -> value` for any tag not in
  `tags`.
- `on_missing_secret`: a callback `(name, file, line) -> None` invoked once per
  undefined `!secret` (with `OPT_SECRETS`) instead of raising; the node resolves
  to `None` and the load continues, so every miss is collected in one pass. See
  [handling a missing secret](/guides/tags/#handling-a-missing-secret).
- `on_missing_env_var`: the `!env_var` counterpart (with `OPT_ENV_VAR`), called
  per bare undefined variable with no default. See
  [handling a missing environment variable](/guides/tags/#handling-a-missing-environment-variable).

A flag without the argument it needs, or an argument that has nothing to do
under the flags, raises `TypeError` before the input is read: `OPT_INCLUDES` or
`OPT_SECRETS` without `include_dir`, `include_dir` without either of them,
`on_missing_secret` without `OPT_SECRETS`, `on_missing_env_var` without
`OPT_ENV_VAR`, and `tags` or `tag_handler` with `OPT_ROUND_TRIP` (a round-trip
document keeps tags as written). Arguments that miss their flag are checked
first, and the message names every argument that broke the rule that failed.
Passing `None` is the same as not passing the argument. See
[arguments that need a flag](/reference/options/#arguments-that-need-a-flag).

With `OPT_ROUND_TRIP` it returns a [`YAMLRocksDocument`](#yamlrocksdocument) instead of a plain
value; with `OPT_ANNOTATED` it returns
[annotated subclasses](#yamlrocksannotateddict-yamlrocksannotatedlist-yamlrocksannotatedstr).

```python
import yamlrocks

source = """
name: app
port: 8080
"""

yamlrocks.loads(source)
# {'name': 'app', 'port': 8080}
```

See the [loading guide](/guides/loading/) for type resolution, block scalars,
anchors, and merge keys.

### `loads_all`

```python
def loads_all(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
```

Parse every `---`-separated document in the stream into a list, one entry per
document. Each document is read under its own `%YAML` directive, if it has one,
and under the options otherwise (see
[staying upgraded](/guides/yaml-11-vs-12/#staying-upgraded)). `tags` and
`tag_handler` work as on [`loads`](#loads), and raise `TypeError` next to
`OPT_ROUND_TRIP`.

```python
import yamlrocks

source = """
---
a: 1
---
b: 2
"""

yamlrocks.loads_all(source)
# [{'a': 1}, {'b': 2}]
```

With `OPT_ROUND_TRIP`, every entry is an independent
[`YAMLRocksDocument`](#yamlrocksdocument). Each one keeps its own comments,
anchors, and `%YAML` version, and editing one leaves the others alone. An
explicit empty document (a bare `---`) is kept as a null document. Joining the
`to_yaml()` output of the unedited documents reproduces the original stream. A
stream with no documents at all (only comments) returns an empty list, as it
does without `OPT_ROUND_TRIP`, so those comments are not kept; `loads` with
`OPT_ROUND_TRIP` keeps them.

```python
import yamlrocks

docs = yamlrocks.loads_all(
    b"name: app\n---\nport: 8080  # default\n", option=yamlrocks.OPT_ROUND_TRIP
)
docs[1]["port"] = 9090
docs[1].to_yaml()
# b'---\nport: 9090  # default\n'
```

### `load`

```python
def load(
    source: str | bytes | os.PathLike[str] | os.PathLike[bytes] | Any,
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
```

The file-oriented counterpart to [`loads`](#loads). `source` is a path (`str`,
`bytes` or any `os.PathLike`) or an already-open file object. A `bytes` source is
the path of a file, not YAML content. The keyword arguments behave identically
(there is no `root_path`: the source file's path supplies it).

With `OPT_INCLUDES` or `OPT_SECRETS` and no `include_dir`, a path uses the
source file's own directory: includes and the `secrets.yaml` search resolve
against it, and nothing outside it is read. That is almost always what you want.
An open file object has no directory, so with those flags it needs
`include_dir`, as `loads` does. A flag or argument missing its counterpart
raises before the file is opened, as on `loads`. A round-trip
[`YAMLRocksDocument`](#yamlrocksdocument) returned by `load` remembers where it came from in
`origin`, so `doc.save()` can write it back.

```python
import yamlrocks

with open("config.yaml", "w") as f:
    f.write("name: app\nport: 8080\n")

yamlrocks.load("config.yaml")
# {'name': 'app', 'port': 8080}
```

### `load_all`

```python
def load_all(
    source: str | bytes | os.PathLike[str] | os.PathLike[bytes] | Any,
    /,
    *,
    option: int | None = None,
    tag_handler: Callable[[str, Any], Any] | None = None,
    tags: dict[str, Callable[[Any], Any]] | None = None,
) -> list[Any]: ...
```

The file-oriented counterpart to [`loads_all`](#loads_all). Reads a multi-document
file or stream and returns every document as a list.

### `schema_ref`

```python
def schema_ref(
    data: bytes | bytearray | memoryview | str,
    /,
) -> str | None: ...
```

Return the JSON Schema reference declared by an in-file
`# yaml-language-server: $schema=...` directive, or `None` if the document does
not declare one. Only the leading comment block is inspected; the function never
parses the document body and never performs any I/O, so it is always cheap and
safe to call.

Use it to discover a document's declared schema without committing to fetching
or validating against it. To validate, pass `schema="auto"` with a
`schema_resolver` to [`loads`](#loads). See
[in-file schema references](/guides/schema-validation/#in-file-schema-references).

```python
import yamlrocks

doc = """
# yaml-language-server: $schema=https://example.com/c.json
port: 8080
"""

yamlrocks.schema_ref(doc)
# 'https://example.com/c.json'
```

### `yaml_version`

```python
def yaml_version(
    data: bytes | bytearray | memoryview | str,
    /,
) -> str | None: ...
```

Return the version declared by the document's `%YAML` directive (for example
`"1.1"` or `"1.2"`), or `None` if it declares none. Only the stream header is
inspected; the function never parses the document body and performs no I/O. In
a multi-document stream, that is the first document's declaration.

A `%YAML` directive is authoritative: `loads` selects the schema from it,
overriding `OPT_YAML_1_1`/`OPT_UPGRADE_1_1`. It covers only the document it
opens, so `loads_all` reads each document under its own directive, and one
without a directive under the options. Use this detector to tell whether a
file has already been stamped (for example by [`upgrade`](#upgrade)) as 1.2. See
[staying upgraded](/guides/yaml-11-vs-12/#staying-upgraded).

```python
import yamlrocks

yamlrocks.yaml_version(b"%YAML 1.2\n---\nx: 1\n")  # '1.2'
yamlrocks.yaml_version(b"x: 1\n")  # None
```

## Writing

### `dumps`

```python
def dumps(
    obj: Any,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
    serializers: dict[type, Callable[[Any], Any]] | None = None,
    width: int | None = None,
    represent: Callable[
        [Any], YAMLRocksScalar | YAMLRocksSequence | YAMLRocksMapping | None
    ]
    | None = None,
) -> bytes: ...
```

Serialize `obj` to YAML and return `bytes`. `dumps` returns bytes,
not `str`; decode with `.decode()` if you need text.

- `default`: a callable invoked for a value YAMLRocks cannot serialize on its own.
  It receives the value and returns something serializable, or raises to signal
  that the value is unsupported.
- `option`: a bitwise-OR of [`OPT_*` flags](/reference/options/). How `None` is
  rendered is one of these: the default empty node (`key:`), `OPT_NULL_AS_KEYWORD`
  (`key: null`), or `OPT_NULL_AS_TILDE` (`key: ~`). See
  [Null style](/reference/options/#null-style).
- `serializers`: a `{type: func}` registry for emitting custom `!tag value`
  output; `func` receives a value of that exact type and returns a
  [`YAMLRocksTag`](#yamlrockstag) (or `(tag, value)` tuple). The write-side mirror
  of the load-side `tags`. See [emitting custom tags](/guides/tags/#emitting-custom-tags).
- `width`: a best-effort maximum line length. `None` (the default) leaves lines
  unwrapped; an integer folds long scalars and flow collections at safe points
  (never changing the decoded value). See
  [line width](/guides/dumping/#line-width-width). Not supported together with
  `represent` (raises).
- `represent`: a callback invoked for every value, returning a
  [`YAMLRocksScalar`](#yamlrocksscalar) / [`YAMLRocksSequence`](#yamlrockssequence) /
  [`YAMLRocksMapping`](#yamlrocksmapping) node descriptor to control how it emits,
  or `None` to defer to the built-in rendering (byte-for-byte a plain `dumps`,
  save for a few documented corners). The write-side equivalent of a PyYAML
  representer. See [full control with `represent`](/guides/dumping/#full-control-with-represent).

`dumps` also accepts a [`YAMLRocksDocument`](#yamlrocksdocument) to re-emit a round-tripped
document. A document re-emits from its own preserved layout, so none of the
emit-shaping arguments apply to it, and passing one raises: a flag in `option`
raises [`YAMLRocksOptionError`](/reference/exceptions/#option-errors), and
`width`, `serializers`, `default` or `represent` raises `TypeError`, as an
argument a function does not take does. `option=0` and `option=None` are fine.
The style a round-trip document writes edits in comes from the flags it was
loaded with (see [`OPT_ROUND_TRIP`](/reference/options/#combining-flags)).

```python
import yamlrocks

yamlrocks.dumps({"key": "value", "list": [1, 2]})
# b'key: value\nlist:\n  - 1\n  - 2\n'
```

A `dict` with two keys that are written as the same key, like `Decimal("0.1")`
next to `0.1`, raises `YAMLRocksEncodeError`. See
[keys that are written the same](/guides/dumping/#keys-that-are-written-the-same).

See the [dumping guide](/guides/dumping/) for type mappings, the `default` hook,
and emit styles.

### `dump`

```python
def dump(
    obj: Any,
    target: str | os.PathLike[str] | Any = None,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
    serializers: dict[type, Callable[[Any], Any]] | None = None,
    width: int | None = None,
    represent: Callable[
        [Any], YAMLRocksScalar | YAMLRocksSequence | YAMLRocksMapping | None
    ]
    | None = None,
) -> None: ...
```

The file-oriented counterpart to [`dumps`](#dumps). Writes the serialized YAML to
`target`, a path or an open file object, and returns `None`.

Calling `dump(doc)` with no `target` on a round-trip [`YAMLRocksDocument`](#yamlrocksdocument) that
was loaded from disk writes only the changed files back to their original
locations. Like `dumps(doc)`, it takes no flag and no emit argument, and raises
on one before it writes anything. `dump(doc, target)` goes through `dumps`, with
the same rules.

<!-- verify: skip -->

```python
import yamlrocks

yamlrocks.dump({"name": "app", "port": 8080}, "config.yaml")
```

### `to_json`

```python
def to_json(
    obj: Any,
    /,
    *,
    default: Callable[[Any], Any] | None = None,
    option: int | None = None,
) -> bytes: ...
```

Serialize `obj` to JSON and return `bytes`. Output is compact by default;
`OPT_INDENT_2`/`OPT_INDENT_4` pretty-print and `OPT_SORT_KEYS` orders object
keys. Accepts a plain object, a [`YAMLRocksDocument`](#yamlrocksdocument), or a
[`YAMLRocksDocumentView`](#yamlrocksdocumentview) (so a sub-tree can be exported directly).

JSON is the lossy subset of YAML: tags are dropped, non-finite floats become
`null`, non-string scalar keys are stringified (`1` becomes `"1"`), and a
collection used as a key raises `YAMLRocksEncodeError`. JSON _import_ needs no special
function. JSON is valid YAML 1.2, so [`loads`](#loads) already parses it. See
the [JSON guide](/guides/json/).

```python
import yamlrocks

source = """
name: app
ports: [80, 443]
"""

yamlrocks.to_json(yamlrocks.loads(source))
# b'{"name":"app","ports":[80,443]}'
```

## Async

These coroutines run the matching sync call in a worker thread so an asyncio
application never blocks its loop, replacing hand-written `loop.run_in_executor`
plumbing. They cover the operations where the offload actually pays off: the
native scan/parse releases the GIL on byte input (so loading runs truly in
parallel, including on free-threaded CPython), and the file variants move disk
I/O off the loop too.

There is intentionally no `async_dumps` or `async_to_json`: serializing a Python
object holds the GIL for the object traversal and only frees it for the final
byte emit, so a thread offload buys little. Use `asyncio.to_thread(dumps, obj)`
directly in the rare case it matters.

| Coroutine                      | Wraps                     | Notes                                 |
| ------------------------------ | ------------------------- | ------------------------------------- |
| `async_loads(data, ...)`       | [`loads`](#loads)         | Same keyword arguments.               |
| `async_load(source, ...)`      | [`load`](#load)           | Offloads the file read and the parse. |
| `async_load_all(source, ...)`  | [`load_all`](#load_all)   | Multi-document file.                  |
| `async_loads_all(data, ...)`   | [`loads_all`](#loads_all) | Multi-document in-memory stream.      |
| `async_dump(obj, target, ...)` | [`dump`](#dump)           | Offloads the serialize and the write. |

```python
import yamlrocks


async def read_config(path):
    return await yamlrocks.async_load(path, option=yamlrocks.OPT_INCLUDES)
```

The full GIL release applies to the plain fast path. With a `tag_handler`,
`schema`, annotated mode, or round-trip, work interleaves Python calls and the
loop is freed only partially. There is no async tag resolution: a `tags` or
`tag_handler` function still runs synchronously inside the worker thread.

See [async loading](/guides/loading/#async-loading-off-the-event-loop) and
[async dumping](/guides/dumping/#async-dumping) for runnable examples and the
full rationale for there being no async serializer.

## Upgrading

### `upgrade`

```python
def upgrade(
    data: bytes | bytearray | memoryview | str,
    /,
    *,
    preserve_comments: bool = True,
) -> bytes: ...
```

Rewrite a YAML 1.1 document to canonical YAML 1.2 and return `bytes`. This
normalizes scalars whose meaning changed between the versions: `yes`/`no`/`on`/`off`
become `true`/`false`, `0777` becomes `511`, sexagesimal numbers are expanded,
and so on.

With `preserve_comments=True` (the default) it keeps comments, anchors, and
layout, changing only the scalars that differ. With `preserve_comments=False` it
reformats the document from scratch.

The result is stamped with a `%YAML 1.2` version directive so it declares itself
as 1.2 and is read back as such (not re-coerced under `OPT_UPGRADE_1_1`). Every
document of a multi-document stream is returned and stamped, with a `...`
closing the one before it. With the default `preserve_comments=True` that
includes empty documents, and a document that needed no rewrite keeps its
source text, unless the stream mixes line endings or holds a comment that
cannot be placed in a single document. A document it rebuilds is written in
the line ending its source uses throughout (`\n`, `\r\n` or `\r`), where
`preserve_comments=False` writes `\n`, like `dumps`.
Re-upgrading an already-stamped document is idempotent. See
[the upgrade path](/guides/yaml-11-vs-12/#the-upgrade-path).

```python
import yamlrocks

source = """
enabled: yes
mode: on
"""

yamlrocks.upgrade(source)
# b'%YAML 1.2\n---\n\nenabled: true\nmode: true\n'
```

See [YAML 1.1 vs 1.2](/guides/yaml-11-vs-12/) for the full list of changes.

## Includes

These helpers operate on a round-trip [`YAMLRocksDocument`](#yamlrocksdocument) loaded with
`OPT_INCLUDES`, so that edits to values living in included files can be written
back. See the [includes guide](/guides/includes/).

### `dump_includes`

```python
def dump_includes(
    doc: YAMLRocksDocument,
    /,
    *,
    include_dir: str | os.PathLike[str] | None = None,
) -> None: ...
```

Write modified included files, and each `secrets.yaml` with an edit inside one of
its secrets, back to disk. Each goes to the source path it was loaded from
(tracked on the document when it was read), not to a new location. Only files
whose content actually changed are written; the root document is left untouched.
`include_dir` is optional and ignored; it is accepted only for call-site symmetry
with `load`, and passing a different directory does **not** rebase the writes.

Raises `YAMLRocksIncludeConfinementError`, before anything is written, when one
of these files would now land outside the include directory the document was
loaded with. Raises `YAMLRocksIncludeError`, also before anything is written, when
another program changed a `secrets.yaml` that has an edit to write. `save()` does
the same. See [security](/reference/security/).

### `dump_includes_map`

```python
def dump_includes_map(doc: YAMLRocksDocument, /) -> dict[str, bytes]: ...
```

Return a mapping of `{source-file path: new contents}` without writing anything.
Useful for previewing a change, staging it in a buffer, or routing the bytes
somewhere other than the filesystem. A `secrets.yaml` is in it when a secret in
it was edited, or when the document also reads that file with `!include`, and
then with all of its content.

## Types

### `YAMLRocksDocument`

Returned by `loads`/`load` with `OPT_ROUND_TRIP`. A `YAMLRocksDocument` preserves
comments, anchors, scalar styles, and formatting; editing a value re-emits the
document with the rest of it preserved. Pass it back to `dumps` or `dump`
to serialize.

| Member                    | Description                                                                                             |
| ------------------------- | ------------------------------------------------------------------------------------------------------- |
| `origin: str \| None`     | The path the document was loaded from, or `None`.                                                       |
| `explicit_start: bool`    | Whether the document began with an explicit `---` marker. Read-only.                                    |
| `__len__()`               | Number of top-level entries, or of documents in a stream of several.                                    |
| `__getitem__(key)`        | Read a value. A nested mapping or sequence returns a [`YAMLRocksDocumentView`](#yamlrocksdocumentview). |
| `__iter__()`              | Iterate the top-level keys of a mapping, the items of a sequence, or the documents of a stream.         |
| `__setitem__(key, value)` | Set a value; the change is reflected by `to_yaml`.                                                      |
| `__delitem__(key)`        | Delete a mapping key or sequence item; raises `KeyError`/`IndexError` if absent.                        |
| `__contains__(key)`       | Membership test.                                                                                        |
| `get(key, default=None)`  | Read with a fallback.                                                                                   |
| `append(value)`           | Add an item to the end of a sequence document.                                                          |
| `insert(index, value)`    | Add an item before `index`, as `list.insert` does: an index past either end inserts at that end.        |
| `insert(k, v, before=n)`  | On a mapping document, add the key `k` right above the entry `n`; `after=n` puts it below.              |
| `extend(values)`          | Append every value of an iterable; nothing is added when one of them cannot be converted.               |
| `pop(index=-1)`           | Remove an item (the last by default) and return it as plain data; raises `IndexError` like `list.pop`.  |
| `keys()`                  | List of top-level keys.                                                                                 |
| `values()`                | List of top-level values, as `[]` reads them.                                                           |
| `items()`                 | List of top-level `(key, value)` pairs.                                                                 |
| `set_origin(path)`        | Set the path used by `save()`.                                                                          |
| `save(path=None)`         | Write to `path` (or `origin`); returns the list of files written.                                       |
| `range()`                 | `(start_line, start_col, end_line, end_col)`, all 1-based.                                              |
| `to_yaml()`               | Re-emit the document as `bytes`.                                                                        |
| `to_dict()`               | A plain `dict`/`list` snapshot, without annotations.                                                    |
| `walk()`                  | List of `(path_tuple, value)` pairs for every leaf; an alias or a merged-in value is one leaf.          |
| `locate(path)`            | The [`YAMLRocksNode`](#yamlrocksnode) at a data path (scalar leaves included), or `None` if unresolved. |
| `node`                    | The root [`YAMLRocksNode`](#yamlrocksnode) cursor for metadata access (comments, location, style).      |
| `to_tree()`               | An immutable [`YAMLRocksTreeNode`](#yamlrockstreenode) snapshot of the whole tree, or `None` if empty.  |
| `anchors`                 | `dict[str, list[YAMLRocksNode]]`: each name to the definitions the cursor reaches, in source order.     |

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# c\nname: app  # inline\nport: 8080\n", option=yamlrocks.OPT_ROUND_TRIP
)
doc["port"] = 9090
doc.to_yaml()
# b'# c\nname: app  # inline\nport: 9090\n'
```

```python
doc.keys()  # ['name', 'port']
doc.to_dict()  # {'name': 'app', 'port': 9090}
doc.walk()  # [(('name',), 'app'), (('port',), 9090)]
doc.range()  # (2, 1, 3, 11)  the body spans line 2, col 1, to the end of 'port: 8080'
```

`locate(path)` maps a data path, the kind a validator emits to say where a failure
is (`["servers", 1, "port"]`), onto the source. Unlike item access, it returns a
positioned [`YAMLRocksNode`](#yamlrocksnode) even for a scalar leaf, so a validation
error can point at the exact `file:line:column`. It returns `None` when the path
does not resolve, so a caller can retry with shorter prefixes to fall back to the
nearest enclosing container. In a multi-document stream it resolves against the
first document (a leading `int` is a key/index, not a document selector).

```python
doc = yamlrocks.loads(b"port: not-a-number\n", option=yamlrocks.OPT_ROUND_TRIP)
node = doc.locate(["port"])
node.line, node.column  # (1, 7), the value, 1-indexed
node.range()  # (1, 7, 1, 19)
doc.locate(["missing"])  # None
```

Reads agree with `to_dict()`. A key that a merge key (`<<`) brings in reads,
counts, and iterates like any other key, an explicit key wins over a merged one,
and an earlier merge source wins over a later one. A path through an alias or a
merge resolves to the node where the value is written, and a negative index
counts from the end. `keys()`, `values()`, and `items()` need a single mapping
document and raise `TypeError` on a stream or a sequence.

Writes stay local. Assigning a key the mapping only has through a merge adds
it to the mapping, an override that wins over the merged value; the mapping
merged in is untouched. Deleting such a key raises `ValueError`, as there is no
entry of its own to delete. A [`YAMLRocksNode`](#yamlrocksnode) reached
through a merge reads, but refuses every change with `ValueError`.

A `str` with a line break goes in as a literal block (`|`) wherever one can
stand, the way [`dumps`](#dumps) writes it, through every way of writing a
value: `__setitem__`, `append`, `insert`, `extend`, a new key, and the strings
inside an assigned `dict` or `list`. Over a block scalar a `str` keeps the
style: `|` stays `|`, and `>` stays `>` unless the text has a line break
inside, which makes it `|`. Inside a flow collection, as a key, and for a text a block
cannot hold as it is (a leading blank, a `\r`, a control character, a NEL, LS,
or PS), it is double-quoted; an empty string is `""`. A
[`YAMLRocksScalar`](#yamlrocksscalar) with a style of its own keeps that style.
See [a text over more lines](/guides/round-trip/#a-text-over-more-lines).

A `date` or `datetime` is written plain, in ISO 8601, in a document loaded with
`OPT_TIMESTAMPS` or `OPT_PYYAML_COMPAT`. Any other document would read it back
as a string, so there it raises `TypeError`. A `datetime` no YAML timestamp can
hold, with seconds in its offset, raises `ValueError`. See
[assigning a date](/guides/round-trip/#assigning-a-date).

A `YAMLRocksDocumentView`, a `YAMLRocksNode`, or a `YAMLRocksDocument`, on its own
or inside a `list` or `dict`, is written as an independent copy of the node it
stands for, through every way of writing a value. The copy keeps comments, tags,
quotes, and number text. An alias whose anchor does not apply at the new place is
written out, and anchors inside the copy are dropped. A directive stays a
directive, or raises `YAMLRocksIncludeError` where it would not read the same. A
copy that holds too many nodes raises like an alias bomb, one nested too deep
raises `ValueError`, and a parsed node used as a mapping key raises `TypeError`.
See [copying and moving a part](/guides/round-trip/#copying-and-moving-a-part).

A `dict` with two keys that would be written as the same key, like
`Decimal("0.1")` next to `0.1`, raises `ValueError`: the second would hide the
first when the document is read back.

When the stream holds several documents with content, the object behaves as a
list of them: `len()` counts the documents, iterating yields them, `doc[n]` reads
the nth one (empty documents are not counted, and `doc[-1]` is the last),
`doc[n] = value` replaces it, `del doc[n]` removes it, and `to_dict()` returns a
list. For a mapping or sequence document, `doc[n]`
is a [`YAMLRocksDocumentView`](#yamlrocksdocumentview): everything you do through
it, its nested views, and its `node` cursor reads and edits that document alone,
with its own anchors. A scalar document reads as its plain value, which has no
`node`; load the stream with `loads_all(..., option=OPT_ROUND_TRIP)` to get an
object per document, each with its own cursor.
The document-wide `node`, `locate`, `anchors`, `walk`, and `range` address the
first document. A view or cursor taken before `del doc[n]` raises `KeyError`
afterwards, rather than reading whichever document moved into its place.

```python
doc = yamlrocks.loads(
    b"name: app\n---\nport: 8080  # default\n", option=yamlrocks.OPT_ROUND_TRIP
)
len(doc)  # 2
doc[1]["port"] = 9090
doc[1].node["port"].comment  # 'default'
doc.to_yaml()
# b'name: app\n---\nport: 9090  # default\n'
```

:::note[Round-trip fidelity]
An unmodified document re-emits byte-for-byte. When you edit a value, the rest of
the document is preserved, comments, blank lines, inline-comment alignment,
scalar styles, and block-versus-flow layout included.
:::

### `YAMLRocksDocumentView`

A live proxy onto a nested mapping or sequence inside a `YAMLRocksDocument`. Indexing a
`YAMLRocksDocument` into a nested node returns a `YAMLRocksDocumentView`, and edits write through
to the underlying document.

It supports the same navigation as `YAMLRocksDocument` (`__len__`, `__iter__`,
`__getitem__`, `__setitem__`, `__delitem__`, `__contains__`, `get`, `keys`,
`values`, `items`, `range`, `to_yaml`, `to_dict`, `walk`) plus `unwrap()`, which
returns the node as plain Python objects, and `node`, the
[`YAMLRocksNode`](#yamlrocksnode) cursor at this view's position. Iterating a
mapping view yields its keys and a sequence view its items, and sequence
indices may be negative.

A view follows aliases and merge keys the way `to_dict()` does: a value that is
an alias of a mapping or sequence reads as a view of the anchored definition,
and merged keys show up in `[]`, `in`, `len`, `get`, `keys`, and iteration.
Writing through an alias raises `ValueError`, since the change would show up at
every alias of the same anchor. Edit the anchored definition, or `detach()` the
alias first to give it its own copy. A write into a value a merge brings in
raises the same way, while assigning a merged key itself adds an override to
the mapping. A view follows its path again on every read, so one taken below an
alias never reads the definition once the alias is detached: it reads the copy
where its path still leads there, and raises `KeyError` (`stale view`) where it
does not. A view of a sequence item follows that item when an earlier one is
deleted, keeps reading it once the item is assigned, and goes stale once the
item itself is deleted. A `YAMLRocksNode` cursor does the same, raising
`KeyError` (`stale node`).

A sequence view, and a document whose root is a sequence, grows and shrinks
like a `list`: `append(value)`, `insert(index, value)`, `extend(values)`, and
`pop(index=-1)`. A new value is converted the way `view[i] = value` converts
it, and `pop` returns the removed item as plain data, the way `unwrap()` would.
Assigning one past the end (`view[len(view)] = value`) stays an `IndexError`.
A value that would nest deeper than the maximum nesting depth (1000) where it
is written raises `ValueError`, on assignment as well, and changes nothing: the
document could not be read back otherwise.
On a mapping, or on a stream of several documents, these methods raise
`TypeError`. A handle on an item follows it when items are added in front of
it, and goes stale once `pop` removes it. A new item goes into the source of
the list, a block list or a flow list alike; see
[Adding and removing list items](/guides/round-trip/#adding-and-removing-list-items)
for how the new items are written.

A mapping view, and a document whose root is a mapping, take
`insert(key, value, before=k)` or `insert(key, value, after=k)`: the new key
goes right above or right below the entry of `k`, where assigning would put it
last. The key and the value are converted as `view[key] = value` converts them,
and `key` and `value` are positional only. It raises `TypeError` without a
neighbour, with both, on a sequence, or on a stream of several documents;
`KeyError` when the mapping has no entry `k` of its own (a key only a merge key
brings in has none, while `before="<<"` names the merge key); and `ValueError`
when the mapping has `key` already, or is reached through an alias. A key only
a merge key brings in can be inserted, which adds an override, as assigning it
does. Handles on the other entries keep reading their own entry; see
[Inserting a key next to another](/guides/round-trip/#inserting-a-key-next-to-another)
for how the new key is written.

```python
import yamlrocks

doc = yamlrocks.loads(
    b"server:\n  host: localhost\n  port: 80\n", option=yamlrocks.OPT_ROUND_TRIP
)
server = doc["server"]  # a YAMLRocksDocumentView
server["port"] = 443  # writes through to doc
doc.to_yaml()
# b'server:\n  host: localhost\n  port: 443\n'
```

### `YAMLRocksNode`

A metadata-bearing handle onto a single node, obtained from `YAMLRocksDocument.node` (the
root cursor) or `YAMLRocksDocumentView.node`. Where item access resolves scalars to plain
values, indexing a `YAMLRocksNode` always returns another `YAMLRocksNode` (scalars included), so
comments, source location, style, anchor, and tag stay reachable for any node in
the tree. See the [round-trip guide](/guides/round-trip/#the-node-cursor-comments-styles-and-locations).

| Member             | Description                                                                                                                 |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| `value`            | The resolved Python value; assignable (keeps comments, anchor, tag). On a key, assigning renames it.                        |
| `key`              | The `YAMLRocksNode` on the key of this entry, or `None` for the root, a sequence item, and a key.                           |
| `comment`          | Inline comment trailing the value, bare of `#`; assignable, `None` to clear.                                                |
| `comment_before`   | Standalone comment line(s) above the node; assignable, `None` to clear.                                                     |
| `line` / `column`  | 1-based source position.                                                                                                    |
| `range()`          | `(start_line, start_col, end_line, end_col)`, all 1-based, for underlining the span.                                        |
| `offset`           | 0-based byte offset of the first source character, in the source as UTF-8.                                                  |
| `end_offset`       | 0-based byte offset just past the last source character.                                                                    |
| `char_offset`      | `offset` in characters: indexes the source as a `str`.                                                                      |
| `end_char_offset`  | `end_offset` in characters.                                                                                                 |
| `file`             | Source file path, or `None` for a node written in a string or bytes, and without includes.                                  |
| `style`            | `plain`, `single`, `double`, `literal`, `folded`, `block`, `flow`, `alias`, or `null`. Assignable on a scalar, see below.   |
| `anchor`           | Anchor name (`&name`), or `None`; assignable. Unique; `None` clears. Refused on an alias, or while an alias uses it.        |
| `tag`              | Explicit tag (`!!str`, `!custom`), or `None`. Assignable, `None` removes it; see below.                                     |
| `is_alias`         | `True` if this node is an alias (`*name`).                                                                                  |
| `target`           | For an alias, the defining `YAMLRocksNode`; otherwise `None`.                                                               |
| `aliases`          | For a definition, the alias `YAMLRocksNode`s referencing it (else `[]`).                                                    |
| `make_alias(name)` | Replace this node with an alias of an earlier-defined anchor. Raises if none is defined yet, or if the node is a directive. |
| `detach()`         | Replace an alias with an independent deep copy (a new `YAMLRocksNode`). Raises on a non-alias, or a copy too big or deep.   |
| `__getitem__(key)` | Index a child, returning a `YAMLRocksNode`. Follows aliases and merge keys; a negative index counts from the end.           |

On a node a directive resolved to (`!include*`, `!secret`, `!env_var`), `comment`,
`comment_before`, `comment_after`, and `tag` belong to the directive, in the file
that holds it: `tag` is the directive's tag, such as `!include`, and a comment you
set is written on the directive's line. The comments and tag inside the included
file stay there. A directive is a single line, so it takes a `comment_after` only
as the root of a document in its own file: the root file, or a file an
`!include_dir_*` directive reads.

`key` is how you get the position of a key, and how you rename it: see
[the key of an entry](/guides/round-trip/#the-key-of-an-entry). A new name the
mapping has already raises `ValueError`.

Assigning a `!secret` or `!env_var` the `value` it already resolved to keeps the
directive. A different value replaces it. See
[secrets and environment variables](/guides/round-trip/#secrets-and-environment-variables).

```python
import yamlrocks

doc = yamlrocks.loads(
    b"server:\n  port: 8080  # the http port\n", option=yamlrocks.OPT_ROUND_TRIP
)
port = doc.node["server"]["port"]
port.value  # 8080
port.comment  # 'the http port'
port.line  # 2
port.style  # 'plain'

port.value = 8443
port.comment = "now uses TLS"
doc.to_yaml()
# b'server:\n  port: 8443 # now uses TLS\n'
```

Setting `tag` writes the tag into the source in front of the value (and in front
of its anchor: `!t &a`), and the data follows it: `"!!str"` on `5` reads as
`"5"`. It raises `ValueError` for a tag the value does not read as (`"!!int"` on
`abc`), for `!!merge`, for a named handle (`!e!x`) the file has no `%TAG` line
for, for a tag the load options resolve (`!include`, `!secret`, `!env_var` with
their option on), on an alias, on a mapping key, and on a directive.

Setting `style` to `plain`, `single`, `double`, `literal`, or `folded` rewrites
the scalar in that style; `auto` picks the style the value gets as a new
value, whatever style is there now: a literal block for a text over more lines
where one can stand, else plain where `dumps` writes it plain, else quoted.
`null` writes an
empty text as no text at all, the way `key: !!str` is written, which is how an
empty value reads; an empty value is in that style already. It raises
`ValueError` when the text would not read back as the same value in that style
(`plain` on the string `"5"`, `single` on a text with a line break, a block
style inside a flow collection, `null` on an untagged `''`, which would read as
`None`), and `TypeError` on a collection or an alias. A refused tag or style
leaves the document as it was, and setting the old one back writes the source
again.

Both are checked as the document reads the node, and as the file it is written
in reads it on its own: a 1.1 document can include a file with `%YAML 1.2`,
which reads `yes` as a string where the document reads a bool. So `!!bool` on
its `yes` is refused there, and so is taking the tag off `!!str yes`, unless
the file wrote it without one.

### `YAMLRocksTreeNode`

An immutable snapshot returned by `YAMLRocksDocument.to_tree()`, holding every
node's value and presentation metadata at once. Where a
[`YAMLRocksNode`](#yamlrocksnode) cursor looks its node up from the root on each
access, a snapshot owns its children, so walking a large document is a single
pass. Each node reports the same comments, style, tag, and anchor a cursor at
that position does, and the same source position. Mapping keys are nodes too, so
this is the way to get the position of every key, a repeated one included. The
snapshot does not change when the document is edited afterwards.

| Member            | Description                                                                                                                                                                   |
| ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `kind`            | `scalar`, `sequence`, `mapping`, or `alias`.                                                                                                                                  |
| `value`           | A scalar's resolved Python value, a tuple of child nodes, a tuple of `(key, value)` node pairs, or an alias's anchor name.                                                    |
| `comment`         | Inline comment trailing the value, bare of `#`, or `None`.                                                                                                                    |
| `comment_before`  | Standalone comment line(s) above the node, or `None`. For a mapping value, the comment above its key.                                                                         |
| `comment_after`   | Trailing comment block of a collection (above a flow one's bracket) or the root, or `None`.                                                                                   |
| `style`           | `plain`, `single`, `double`, `literal`, `folded`, `block`, `flow`, `alias`, or `null`.                                                                                        |
| `anchor`          | Anchor name (`&name`), or `None`.                                                                                                                                             |
| `tag`             | Explicit tag (`!!str`, `!custom`), or `None`.                                                                                                                                 |
| `is_merge_key`    | `True` for a merge key: an untagged plain `<<`, a scalar or empty key tagged `!!merge` (quoted or not), or an alias key to one. An untagged quoted `"<<"` is an ordinary key. |
| `line` / `column` | 1-based source position.                                                                                                                                                      |
| `range()`         | `(start_line, start_col, end_line, end_col)`, all 1-based.                                                                                                                    |
| `offset`          | 0-based byte offset of the first source character, in the source as UTF-8.                                                                                                    |
| `end_offset`      | 0-based byte offset just past the last source character.                                                                                                                      |
| `char_offset`     | `offset` in characters: indexes the source as a `str`.                                                                                                                        |
| `end_char_offset` | `end_offset` in characters.                                                                                                                                                   |
| `file`            | Source file path, or `None` for a node written in a string or bytes, and without includes.                                                                                    |

Aliases and merge keys are kept as written, so the caller decides whether to
expand them. A document wrapping several documents raises `ValueError`; load
those with [`loads_all`](#loads_all) and `OPT_ROUND_TRIP` to get one document each.

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# the service\nname: app\nports: [80, 443]\n", option=yamlrocks.OPT_ROUND_TRIP
)
(name_key, name), (_, ports) = doc.to_tree().value
(name_key.value, name.value, name.comment_before)
# ('name', 'app', 'the service')
(ports.style, [port.value for port in ports.value])
# ('flow', [80, 443])
```

### `YAMLRocksAnnotatedDict` / `YAMLRocksAnnotatedList` / `YAMLRocksAnnotatedStr`

Returned by `loads`/`load` with `OPT_ANNOTATED`. These subclass the matching
builtin (`dict`, `list`, `str`) and behave exactly like it, with extra attributes
that record where the value came from:

| Attribute                        | Description                                                                                                                                                                            |
| -------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `__line__: int`                  | 1-based line where the node starts.                                                                                                                                                    |
| `__column__: int`                | 1-based column where the node starts.                                                                                                                                                  |
| `__file__: str \| None`          | Source file path, or `None` for in-memory input.                                                                                                                                       |
| `__config_file__: str \| None`   | The same value as `__file__`, under the name Home Assistant uses. Writing either name writes both.                                                                                     |
| `__end_line__: int`              | 1-based line just past the node's last character (like PyYAML's `end_mark`).                                                                                                           |
| `__end_column__: int`            | 1-based column just past the node's last character.                                                                                                                                    |
| `__offset__: int`                | 0-based byte offset of the node's first source character.                                                                                                                              |
| `__end_offset__: int`            | 0-based byte offset just past the node's last source character (exact, even for quoted scalars). `source[__offset__:__end_offset__]` slices the verbatim source token.                 |
| `__style__: str`                 | (`YAMLRocksAnnotatedStr` only) source style: `plain`, `single`, `double`, `literal` (`\|`), `folded` (`>`).                                                                            |
| `__source_tag__: str \| None`    | The tag that produced the node: a config directive (`!secret`/`!env_var`/`!include*`) or a custom `!mytag`; `None` for a plain inline scalar or a core `!!type` tag.                   |
| `__source_target__: str \| None` | The directive's argument (secret name, include path, env-var spec); `None` when there is no directive. With `__source_tag__`, reconstructs the directive (e.g. `!secret db_password`). |

The position attributes are writable on every annotated type. On the dict and
list a wrong type raises `TypeError`, a negative number `OverflowError`, and
deleting one `AttributeError`. `YAMLRocksAnnotatedDict` and `YAMLRocksAnnotatedList` can be
subclassed; a subclass keeps its positions through `copy`, `deepcopy`, and
`pickle`, while a load always returns the base classes.

The three booleans `is_secret`, `is_env_var`, and `is_include` are convenience
predicates over `__source_tag__` for the built-in config tags (`is_include`
spans all five `!include*` variants). They are also on the round-trip
[`YAMLRocksNode`](#yamlrocksnode).

String scalars become `YAMLRocksAnnotatedStr`. By default non-string scalars stay
plain; add `OPT_ANNOTATE_NUMBERS` to also annotate integers and floats as
`YAMLRocksAnnotatedInt` / `YAMLRocksAnnotatedFloat` (same attributes; `bool`/`None` are
never annotated, as Python forbids subclassing them).

```python
import yamlrocks

data = yamlrocks.loads(b"server:\n  host: localhost\n", option=yamlrocks.OPT_ANNOTATED)
data.__line__  # 1
data.__column__  # 1
data.__file__  # None
type(data["server"]["host"]).__name__  # 'YAMLRocksAnnotatedStr'
```

See the [annotated mode guide](/guides/annotated/).

### `YAMLRocksTag`

A custom-tagged value surfaced by `OPT_PASSTHROUGH_TAG`. Construct one with
`YAMLRocksTag(tag, value)`; passing one to `dumps` emits `!tag value`, so it
round-trips. See [emitting custom tags](/guides/tags/#emitting-custom-tags).

| Member       | Description                                                  |
| ------------ | ------------------------------------------------------------ |
| `tag: str`   | The tag, including its leading `!`, for example `"!custom"`. |
| `value: Any` | The underlying parsed scalar or node.                        |

```python
import yamlrocks

tag = yamlrocks.loads(b"v: !custom 5", option=yamlrocks.OPT_PASSTHROUGH_TAG)["v"]
tag.tag  # '!custom'
tag.value  # '5'
```

See the [custom tags guide](/guides/tags/).

### `YAMLRocksScalar`

A node descriptor returned by a [`dumps`](#dumps) `represent` callback to emit a
value as a scalar. `YAMLRocksScalar(value, *, tag=None, style="auto",
comment=None, comment_before=None, comment_after=None)`.

| Member                                       | Description                                                                                       |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `value: str`                                 | The scalar text to emit.                                                                          |
| `tag: str \| None`                           | An optional explicit tag (including its leading `!`).                                             |
| `style: str`                                 | `"auto"` (let the emitter choose), `"plain"`, `"single"`, `"double"`, `"literal"`, or `"folded"`. |
| `comment`, `comment_before`, `comment_after` | Optional comments; see [comments on descriptors](#comments-on-descriptors).                       |

#### Comments on descriptors

All three descriptors accept the keyword-only `comment`, `comment_before`, and
`comment_after` arguments, and expose them as read-only properties. They follow
the same rules as the [`YAMLRocksNode`](#yamlrocksnode) comment properties, so
comments land where they would after loading and editing a document:

- The text is bare, without the leading `#`.
- `comment` is the inline comment after the value. It must be a single line;
  a line break raises `ValueError`.
- A character YAML does not allow in a document, such as a control character
  other than a tab, raises `ValueError` in any of the three.
- `comment_before` is the comment above the node. For a mapping value it
  renders above the key. It can span several lines.
- `comment_after` is the comment block after a block mapping or sequence, above
  the closing bracket of a flow one, or at the end of the document for the root.
  Anywhere else there is no place to render it, so it raises `ValueError`.
- A mapping key must stay on one line, so a key accepts only `comment_before`.
- Inside a flow collection, comments put each entry on its own line.

```python
import yamlrocks

S = yamlrocks.YAMLRocksScalar


def represent(value):
    return value if isinstance(value, S) else None


yamlrocks.dumps(
    {"name": S("app", comment="the service name", comment_before="Service")},
    represent=represent,
)
# b'# Service\nname: app # the service name\n'
```

### `YAMLRocksSequence`

A node descriptor returned by a `represent` callback to emit a value as a
sequence. `YAMLRocksSequence(items, *, tag=None, flow=None, comment=None,
comment_before=None, comment_after=None)`. `items` is an
iterable of host objects, each re-dispatched through `represent`; `flow=True`
forces flow (`[a, b]`) style. The comment arguments work as for
[`YAMLRocksScalar`](#comments-on-descriptors). See
[full control with `represent`](/guides/dumping/#full-control-with-represent).

### `YAMLRocksMapping`

A node descriptor returned by a `represent` callback to emit a value as a
mapping. `YAMLRocksMapping(pairs, *, tag=None, flow=None, comment=None,
comment_before=None, comment_after=None)`. `pairs` is an iterable of
`(key, value)` tuples, each re-dispatched through `represent`; `flow=True`
forces flow (`{a: b}`) style. The comment arguments work as for
[`YAMLRocksScalar`](#comments-on-descriptors).

### `YAMLRocksTags`

A registry mapping custom tags to handler functions, passed as the `tags`
argument to `loads`/`load`. It is a `dict` subclass, so a plain `{tag: func}`
mapping works just as well; `YAMLRocksTags` only adds a `register` decorator. Each
function is called with the tag's resolved inner value.

| Member                     | Description                                                        |
| -------------------------- | ------------------------------------------------------------------ |
| `register(tag, func=None)` | Register `func` for `tag`. With one argument, returns a decorator. |

```python
import yamlrocks

tags = yamlrocks.YAMLRocksTags()


@tags.register("!vec")
def make_vec(value):
    return tuple(value)


yamlrocks.loads(b"p: !vec [1, 2]", tags=tags)
# {'p': (1, 2)}
```

A registered tag is resolved before a `tag_handler` catch-all. See the
[custom tags guide](/guides/tags/).

## Exceptions

| Exception              | Base         | Raised when                                              |
| ---------------------- | ------------ | -------------------------------------------------------- |
| `YAMLRocksDecodeError` | `ValueError` | Parsing or validation fails.                             |
| `YAMLRocksEncodeError` | `TypeError`  | A value is not serializable and no `default` handled it. |
| `YAMLRocksOptionError` | `ValueError` | An `option` value is no combination of `OPT_*` flags.    |

`YAMLRocksDecodeError` carries the source location both in its `str()` (for
example `... at line 3, column 1`, or `... in "config.yaml", line 3, column 1`
when the file is known) and as structured `line`, `column`, and `file` attributes
(1-based; `file` is `None` for in-memory input), plus a `message` with the text
alone. See the [exceptions reference](/reference/exceptions/) for the full
set. The concrete class is a subclass such as `YAMLRocksParseError`.

<!-- verify: raises YAMLRocksDecodeError -->

```python
import yamlrocks

yamlrocks.loads(b"a: 'unterminated")
# yamlrocks.YAMLRocksParseError: ... at line 1, column 4
```

See the [exceptions reference](/reference/exceptions/) for the full error model.

## Compatibility shim

For a gradual migration, `yamlrocks.compat` is a PyYAML drop-in:

```python
from yamlrocks import compat

compat.safe_load("a: 1")  # {'a': 1}
compat.safe_dump({"b": 2, "a": 1})  # 'a: 1\nb: 2\n'
```

It exposes `safe_load`, `safe_load_all`, `safe_dump`, `safe_dump_all`, `load`,
`load_all`, `dump`, `dump_all`, and `YAMLError` (which is
`yamlrocks.YAMLRocksDecodeError`). Note that `safe_dump` returns a `str` (or writes to a
stream), matching PyYAML, and `sort_keys=True` is the default there. See
[Migrating from PyYAML](/getting-started/migrating-from-pyyaml/).

## See also

- [Options](/reference/options/): every `OPT_*` flag.
- [Exceptions](/reference/exceptions/): the error model.
- [Loading](/guides/loading/) and [Dumping](/guides/dumping/): the guides.
