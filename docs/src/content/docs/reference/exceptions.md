---
title: Exceptions
description: The YAMLRocks error hierarchy, the metadata each error carries, and how to catch them.
---

Every error YAMLRocks raises derives from a single base, `YAMLRocksError`, which
carries a human-readable `message` plus the source location (`file`, `line`,
`column`) whenever it is known. `str()` puts the two together. Below the base sit
three categories, each of which also subclasses a familiar builtin so existing
handlers keep working:

- **`YAMLRocksDecodeError`** (also a `ValueError`) for anything that goes wrong
  while _reading_ YAML, with a fine-grained subtree for parsing, schema
  validation, includes, secrets, and environment variables.
- **`YAMLRocksEncodeError`** (also a `TypeError`) for anything that goes wrong
  while _writing_ it.
- **`YAMLRocksOptionError`** (also a `ValueError`) for an `option` value that
  is no combination of `OPT_*` flags, or one the call cannot honor.

```text
YAMLRocksError                          .message, .file, .line, .column
├── YAMLRocksDecodeError                (also ValueError), .include_stack
│   ├── YAMLRocksParseError             malformed YAML syntax
│   ├── YAMLRocksDuplicateKeyError      duplicate key (OPT_DUPLICATE_KEYS_ERROR)
│   ├── YAMLRocksComplexKeyError        collection used as a key (OPT_REJECT_COMPLEX_KEYS)
│   ├── YAMLRocksSchemaError            schema validation failed (.schema_path)
│   ├── YAMLRocksIncludeError           !include family
│   │   ├── YAMLRocksIncludeNotFoundError
│   │   ├── YAMLRocksCircularIncludeError
│   │   ├── YAMLRocksIncludeDepthError
│   │   └── YAMLRocksIncludeConfinementError
│   ├── YAMLRocksSecretError
│   │   └── YAMLRocksSecretNotFoundError
│   └── YAMLRocksEnvVarError
├── YAMLRocksEncodeError                (also TypeError)
│   └── YAMLRocksUnserializableError
└── YAMLRocksOptionError                (also ValueError)
```

Catch at whatever level fits: a specific class (`YAMLRocksIncludeNotFoundError`),
a category (`YAMLRocksDecodeError`), the base (`YAMLRocksError`), or the builtin
(`ValueError`). The classes live in `yamlrocks.exceptions` and are also re-exported
on the top-level `yamlrocks` package.

## Structured location

The location is available as attributes, not just in the text. `line` and
`column` are 1-based; `file` is the source path, or `None` for in-memory input.
The line is always a line of `file`, also when that is an included file:

<!-- verify: raises YAMLRocksParseError -->

```python
import yamlrocks

try:
    yamlrocks.loads(b'key: "unterminated')
except yamlrocks.YAMLRocksParseError as exc:
    print(exc.line, exc.column)  # 1 6
    print(exc.file)  # None (loaded from bytes)
    print(exc.message)  # unterminated double-quoted scalar
    print(str(exc))  # unterminated double-quoted scalar at line 1, column 6
    raise
```

`load` (and `load_all`) fill in `file` with the path they read from, so an error
points at the file on disk. `str()` then names the file as well, the way PyYAML
writes it, and lists what included it:

```text
unterminated single-quoted scalar in "/config/lights.yaml", line 3, column 9
  included from "/config/main.yaml", line 12
```

Because `YAMLRocksParseError` is a `YAMLRocksDecodeError`
is a `ValueError`, any of those `except` clauses catches it.

## Reading errors

`YAMLRocksDecodeError` is the category base for every read-side failure. Its
subclasses let you react to a specific cause:

| Exception                          | Raised when                                                                                                                                                    |
| ---------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `YAMLRocksParseError`              | the input is not well-formed YAML                                                                                                                              |
| `YAMLRocksDuplicateKeyError`       | a duplicate key is found under `OPT_DUPLICATE_KEYS_ERROR`                                                                                                      |
| `YAMLRocksComplexKeyError`         | a collection (sequence or mapping) is used as a mapping key under [`OPT_REJECT_COMPLEX_KEYS`](/guides/loading/#rejecting-complex-keys-opt_reject_complex_keys) |
| `YAMLRocksSchemaError`             | [schema validation](/guides/schema-validation/) fails; `.schema_path` is the JSON path of the offending node                                                   |
| `YAMLRocksIncludeNotFoundError`    | an `!include` target does not exist                                                                                                                            |
| `YAMLRocksCircularIncludeError`    | an `!include` chain forms a cycle                                                                                                                              |
| `YAMLRocksIncludeDepthError`       | an `!include` chain is too deep, or a load expands too many files or repeats too many nodes in total                                                           |
| `YAMLRocksIncludeConfinementError` | an `!include` resolves outside `include_dir`, or an included file would be written back outside it                                                             |
| `YAMLRocksSecretNotFoundError`     | a `!secret` name is not in any `secrets.yaml`                                                                                                                  |
| `YAMLRocksEnvVarError`             | an `!env_var` is undefined and has no default                                                                                                                  |

A mistake in the `schema` argument itself is not a reading error: it raises a
plain `ValueError` or `TypeError`, see
[mistakes in the schema](/guides/schema-validation/#mistakes-in-the-schema).
`YAMLRocksSchemaError` is a `ValueError` too, so catch it first to tell the two
apart.

### Errors behind an include

Every reading error also carries `include_stack`: the include directives that
lead to `file`, as `(file, line)` pairs, outermost first. Each pair is the place
a directive is written, so its line is a line of the file next to it.

An error _in_ a file has its own `line` and `column`, and the stack says how the
load got to that file. An error about a file _as a whole_, such as one that is
missing, has none: `file` is the missing file, and the directive to fix is the
last pair of the stack.

Invalid UTF-8 raises a plain `YAMLRocksDecodeError`, in an included file and in
one loaded by itself. Its `line` and `column` are those of the first bad byte. An
included file has to be UTF-8. The main file can be UTF-16 or UTF-32 too, but
text that is malformed in one of those is reported without a position.

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()
with open(os.path.join(config, "main.yaml"), "w") as handle:
    handle.write("name: demo\ndata: !include part.yaml\n")
with open(os.path.join(config, "part.yaml"), "w") as handle:
    handle.write("inner: !include missing.yaml\n")

try:
    yamlrocks.load(os.path.join(config, "main.yaml"), option=yamlrocks.OPT_INCLUDES)
except yamlrocks.YAMLRocksIncludeNotFoundError as exc:
    print(os.path.basename(exc.file), exc.line)  # missing.yaml None
    print([(os.path.basename(file), line) for file, line in exc.include_stack])
    # [('main.yaml', 2), ('part.yaml', 1)]
```

A directive in in-memory input has `None` for its file. The stack is filled in
for an error found while includes, secrets, and environment variables resolve. It
is empty for one found afterwards (a duplicate key, a rejected complex key, a
schema failure), though `file` and `line` still point into the included file.

### Errors from a tag handler

A YAMLRocks error that a [tag handler](/guides/tags/) raises points at the tag:
`file`, `line` and `column` are where the tagged value starts, also in an
included file. A handler can raise `YAMLRocksDecodeError("...")` for a value it
refuses, and the location is filled in.

When the handler parses the text it is given, the position in that text goes
into the message:

<!-- verify: raises YAMLRocksParseError -->

```python
import yamlrocks

source = """
name: demo
data: !yaml "[1"
"""

try:
    yamlrocks.loads(source, tags={"!yaml": yamlrocks.loads})
except yamlrocks.YAMLRocksParseError as exc:
    print(exc.line, exc.column)  # 3 7
    print(exc.message)  # unclosed flow collection at end of input at line 1, column 3
    raise
```

An error that already names a file, such as one from a handler that loads
another file, stays as it is, and so does an exception that is not one of
YAMLRocks.

A handler can also return something Python cannot use as a mapping key, such as a
`list`. That raises a `YAMLRocksDecodeError` at the tag of that key.

The same goes for the other callbacks of a load. An error from
[`on_missing_secret` or `on_missing_env_var`](/guides/tags/#handling-a-missing-secret)
points at the undefined name, and one from a
[`schema_resolver`](/guides/schema-validation/) at the `$schema=` reference.

## Writing errors

`YAMLRocksEncodeError` (a `TypeError`) is raised by `dumps`/`dump` when a value has
no YAML representation, or when
[two keys are written as the same key](/guides/dumping/#keys-that-are-written-the-same).
For a type it cannot write, the concrete class is `YAMLRocksUnserializableError`:

<!-- verify: raises YAMLRocksUnserializableError -->

```python
import yamlrocks

try:
    yamlrocks.dumps({"value": object()})
except yamlrocks.YAMLRocksEncodeError as exc:
    print(exc)
    # type object is not YAML serializable
    raise
```

The usual fix is a `default` callable that maps each unsupported value to
something YAML can represent:

```python
import yamlrocks

yamlrocks.dumps({"value": object()}, default=str)
# b'value: <object object at 0x...>\n'
```

:::tip[default turns "unsupported" into "your problem to map"]
Reach for `default` whenever you dump custom classes, `Decimal`, `pathlib.Path`,
and the like. See [dumping](/guides/dumping/) for the full type table.
:::

## Option errors

`YAMLRocksOptionError` (a `ValueError`) is raised by every function that takes
`option`, before anything else is read, so the input is never looked at. It
covers two kinds of mistake.

The value is no combination of `OPT_*` flags: it sets a bit no flag uses (a
typo, or a flag from a newer version), or it is negative or does not fit in 64
bits. The message names the bits no flag uses, in hex:

<!-- verify: raises YAMLRocksOptionError -->

```python
import yamlrocks

try:
    yamlrocks.loads("key: value", option=1 << 40)
except yamlrocks.YAMLRocksOptionError as exc:
    print(exc)
    # option 0x10000000000 sets bits no OPT_* flag uses: 0x10000000000
    raise
```

The flags are real, but the call cannot honor them: a flag the function does
not take, two flags that contradict each other, a modifier without the flag it
modifies, or a load flag the chosen result has no use for. The
[options reference](/reference/options/#combining-flags) lists every rule. The
message names each flag that broke the rule:

<!-- verify: raises YAMLRocksOptionError -->

```python
import yamlrocks

try:
    yamlrocks.loads("key: value", option=yamlrocks.OPT_ANNOTATE_NUMBERS)
except yamlrocks.YAMLRocksOptionError as exc:
    print(exc)
    # OPT_ANNOTATE_NUMBERS needs OPT_ANNOTATED
    raise
```

A `bool` is not an option, though `True` is the integer 1: `option=True`
raises `TypeError` rather than quietly meaning `OPT_YAML_1_1`.

A keyword argument the flags leave with nothing to do, such as `include_dir`
without `OPT_INCLUDES` or `OPT_SECRETS`, or `tags` next to `OPT_ROUND_TRIP`, is
a `TypeError` too, as an argument the function does not take at all would be.
So is a flag without the argument it needs: `OPT_INCLUDES` or `OPT_SECRETS`
without `include_dir`.
It is checked right after the flags, still before the input is read. The
[options reference](/reference/options/#arguments-that-need-a-flag) lists each
one.

## Compatibility

The [PyYAML shim](/getting-started/migrating-from-pyyaml/) exposes
`yamlrocks.compat.YAMLError`, aliased to the base `YAMLRocksError`, so code written
against PyYAML that does `except yaml.YAMLError` keeps catching both read and
write errors after you switch the import:

```python
import yamlrocks
from yamlrocks import compat

print(compat.YAMLError is yamlrocks.YAMLRocksError)  # True
```

## See also

- [Loading YAML](/guides/loading/): where the decode errors come from.
- [Dumping YAML](/guides/dumping/): where the encode errors come from, and `default`.
- [Schema validation](/guides/schema-validation/): `YAMLRocksSchemaError` and `.schema_path`.
- [Includes](/guides/includes/): the include error subtree.
- [Migrating from PyYAML](/getting-started/migrating-from-pyyaml/): the `YAMLError` alias.
