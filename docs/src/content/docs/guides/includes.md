---
title: Includes
description: Resolve and write back !include directives natively, with no Python constructor.
---

Large configurations rarely live in a single file. The convention popularized by
Home Assistant is to split a configuration across many small files and stitch them
back together with `!include` tags. YAMLRocks understands these tags natively: there
is no Python constructor to register and no per-file overhead, so a configuration
spread over hundreds of files resolves in one fast pass.

Includes are opt-in. Pass `OPT_INCLUDES` and tell YAMLRocks where to look for the
referenced files. With [`load`](/guides/loading/) and a file path you usually do
not even have to: when you omit `include_dir`, includes (and the `secrets.yaml`
search of `OPT_SECRETS`) resolve against that file's own directory, which is
almost always what you want.

That directory is also the boundary: nothing outside it is read, not by an
`!include`, not by a directory include, and not by the `secrets.yaml` search. On
Linux, macOS, and Windows this is checked on the file that was opened, so it also
holds when a directory is swapped for a symlink during the load. See
[security](/reference/security/#includes-and-secrets) for the details and for
other platforms.

## Supported tags

YAMLRocks resolves the native `!include` tag plus four directory-oriented variants:

| Tag                            | Reads               | Produces                      |
| ------------------------------ | ------------------- | ----------------------------- |
| `!include file.yaml`           | one file            | that file's parsed content    |
| `!include_dir_list dir`        | every file in `dir` | a `list`, one entry per file  |
| `!include_dir_named dir`       | every file in `dir` | a `dict` keyed by file stem   |
| `!include_dir_merge_list dir`  | every file in `dir` | the files' lists concatenated |
| `!include_dir_merge_named dir` | every file in `dir` | the files' mappings merged    |

The `_dir_*` tags read every YAML file in the named directory. Use `_list` when
each file contributes one item, `_named` when you want them keyed by filename, and
the `merge_` forms when each file already holds a list or mapping that should be
flattened into one.

Files in a directory are read in sorted filename order. For
`!include_dir_merge_named` that order is also the precedence: if two files define
the same key, the file sorted later wins. This is a cross-file override, so
`OPT_DUPLICATE_KEYS_ERROR` (which guards duplicates inside a single document) does
not turn it into an error. Keep keys unique across a merged directory, or rely on
the documented last-file-wins rule deliberately.

A directive goes where a value goes, never in a mapping key. A key such as
`!include leaf.yaml : 1` raises `YAMLRocksIncludeError`, with the file, line and
column, rather than loading the key `leaf.yaml`. So does an alias in a key that
stands for a directive (`*x : 1` after `a: &x !include leaf.yaml`). The same holds
for `!secret` and `!env_var` when `OPT_SECRETS` or `OPT_ENV_VAR` resolves them.

## Reading a split configuration

The example below is fully runnable: it builds a small configuration tree in a
temporary directory and then loads it. In a real project these files already exist
on disk and you simply point `load` at the entry file.

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()

with open(os.path.join(config, "configuration.yaml"), "wb") as handle:
    handle.write(
        b"name: home\n"
        b"automation: !include automations.yaml\n"
        b"sensors: !include_dir_list sensors\n"
    )

with open(os.path.join(config, "automations.yaml"), "wb") as handle:
    handle.write(b"- alias: night\n  trigger: time\n")

os.mkdir(os.path.join(config, "sensors"))
for name, body in (("a.yaml", b"name: A\n"), ("b.yaml", b"name: B\n")):
    with open(os.path.join(config, "sensors", name), "wb") as handle:
        handle.write(body)

# `load` with a path infers include_dir from the file's own directory.
data = yamlrocks.load(
    os.path.join(config, "configuration.yaml"),
    option=yamlrocks.OPT_INCLUDES,
)

assert data["automation"] == [{"alias": "night", "trigger": "time"}]
assert data["sensors"] == [{"name": "A"}, {"name": "B"}]
```

When you hold the bytes yourself rather than a path (for example, content fetched
over the network), use `loads` and pass `include_dir` explicitly so YAMLRocks knows
where the referenced files live:

```python
raw = open(os.path.join(config, "configuration.yaml"), "rb").read()

data = yamlrocks.loads(raw, option=yamlrocks.OPT_INCLUDES, include_dir=config)
assert data["sensors"] == [{"name": "A"}, {"name": "B"}]
```

:::caution[`loads` needs an explicit `include_dir`]
`loads` only sees bytes, so it cannot guess where includes live. With
`OPT_INCLUDES` or `OPT_SECRETS` and no `include_dir` it raises `TypeError` before
it reads the input, rather than quietly borrowing the current working directory
as the base and the boundary. The same goes for `load` on an open file object,
which has no directory either. `load` with a path is different: it knows the
source path and defaults `include_dir` to that file's directory.

If you really mean the current working directory, say so with
`include_dir="."`.

The other way around, `include_dir` is only for `OPT_INCLUDES` and
`OPT_SECRETS`: passed without either, it would do nothing, so `loads` raises
`TypeError`.
:::

## The directory variants

The four `_dir_*` tags differ only in how they combine the files they read. The
following self-contained example exercises all of them at once:

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()

with open(os.path.join(config, "configuration.yaml"), "wb") as handle:
    handle.write(
        b"lights: !include_dir_named lights\n"
        b"packages: !include_dir_merge_named packages\n"
        b"rules: !include_dir_merge_list rules\n"
    )

os.mkdir(os.path.join(config, "lights"))
with open(os.path.join(config, "lights", "kitchen.yaml"), "wb") as handle:
    handle.write(b"brightness: 80\n")
with open(os.path.join(config, "lights", "hall.yaml"), "wb") as handle:
    handle.write(b"brightness: 40\n")

os.mkdir(os.path.join(config, "packages"))
with open(os.path.join(config, "packages", "p1.yaml"), "wb") as handle:
    handle.write(b"sensor_a: 1\n")
with open(os.path.join(config, "packages", "p2.yaml"), "wb") as handle:
    handle.write(b"sensor_b: 2\n")

os.mkdir(os.path.join(config, "rules"))
with open(os.path.join(config, "rules", "r1.yaml"), "wb") as handle:
    handle.write(b"- one\n- two\n")
with open(os.path.join(config, "rules", "r2.yaml"), "wb") as handle:
    handle.write(b"- three\n")

data = yamlrocks.load(
    os.path.join(config, "configuration.yaml"),
    option=yamlrocks.OPT_INCLUDES,
)

# _named keys each file by its stem.
assert data["lights"] == {"kitchen": {"brightness": 80}, "hall": {"brightness": 40}}
# _merge_named folds the per-file mappings into one.
assert data["packages"] == {"sensor_a": 1, "sensor_b": 2}
# _merge_list concatenates the per-file lists.
assert data["rules"] == ["one", "two", "three"]
```

By default the `_dir_*` tags read only the top level of the directory. Add
`OPT_INCLUDE_DIR_RECURSIVE` to descend into subdirectories as well (top level
first, then deeper, each level visited in sorted order):

```python
data = yamlrocks.load(
    os.path.join(config, "configuration.yaml"),
    option=yamlrocks.OPT_INCLUDES | yamlrocks.OPT_INCLUDE_DIR_RECURSIVE,
)
```

Either way the walk skips hidden entries (any file or directory whose name begins
with `.`), and when `OPT_SECRETS` is active it also skips a `secrets.yaml` (it is
configuration for the [`!secret`](/guides/tags/) feature, not content to include).

A recursive walk follows a symlink to another directory inside `include_dir`. A
symlink back to a directory the walk is already inside is skipped, as following it
would never end. Everything else is still included.

The directories listed count toward the same limit as the files included: 10,000
for one load, over all its includes together. A load also looks at no more than a
million directory entries, of any kind. Beyond either, the load raises
`YAMLRocksIncludeDepthError`.

You can include the same file as often as you like, up to a point: every time after
the first counts against the load's
[node budget](/reference/security/#denial-of-service-protections), ten million nodes
in all. Going over it raises the same error.

## Merging an included file with `<<`

A [merge key](/guides/loading/#anchors-aliases-and-merge-keys) can take an
`!include` as its value: `<<: !include defaults.yaml` folds the included mapping
into the current one, and locally written keys still win. This is the shared
"defaults" idiom (Home Assistant's packages pattern), and it works because the
merge runs after the include resolves:

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()

with open(os.path.join(config, "defaults.yaml"), "wb") as handle:
    handle.write(b"retries: 3\ntimeout: 30\n")

with open(os.path.join(config, "service.yaml"), "wb") as handle:
    handle.write(b"service:\n  <<: !include defaults.yaml\n  timeout: 60\n")

data = yamlrocks.load(
    os.path.join(config, "service.yaml"),
    option=yamlrocks.OPT_INCLUDES,
)

# The included defaults are merged in; the local `timeout` overrides.
assert data["service"] == {"retries": 3, "timeout": 60}
```

## Editing includes and writing them back

The real power of native includes shows up when you combine `OPT_INCLUDES` with
[`OPT_ROUND_TRIP`](/guides/round-trip/). The returned `YAMLRocksDocument` presents the
configuration as one merged tree you can edit, while quietly remembering which
file each value came from. When you write, YAMLRocks puts each change back into its
own source file, and writes only the files that actually changed.

Each included file keeps its original source, so a file you did not touch is
written back **byte-for-byte**. A file you did edit gets your change written
into its own text, as the root file does: editing one automation leaves the
spacing, comments and line endings of the rest of `automations.yaml` as they
were. A file read by a directory include (`!include_dir_*`) is still rendered
again as a whole when you edit it.

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()

with open(os.path.join(config, "configuration.yaml"), "wb") as handle:
    handle.write(b"name: home\nautomation: !include automations.yaml\n")
with open(os.path.join(config, "automations.yaml"), "wb") as handle:
    handle.write(b"- alias: night\n  trigger: time\n")

doc = yamlrocks.load(
    os.path.join(config, "configuration.yaml"),
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES,
)

# The root view keeps the directive itself, not the inlined content.
assert doc.to_yaml() == b"name: home\nautomation: !include automations.yaml\n"

# Edit a value that physically lives in automations.yaml.
doc["automation"][0]["trigger"] = "state"
```

With the edit in place, there are three ways to persist it.

`dump_includes` writes the changed files to disk and leaves the rest untouched:

```python
yamlrocks.dump_includes(doc, include_dir=config)

# Only automations.yaml changed; configuration.yaml still holds the directive.
assert open(os.path.join(config, "automations.yaml"), "rb").read() == (
    b"- alias: night\n  trigger: state\n"
)
assert open(os.path.join(config, "configuration.yaml"), "rb").read() == (
    b"name: home\nautomation: !include automations.yaml\n"
)
```

`dump_includes_map` returns a `{path: bytes}` mapping of what _would_ be written,
without touching the disk: ideal for a preview, a dry run, or a diff:

```python
changes = yamlrocks.dump_includes_map(doc)
# {'.../automations.yaml': b'- alias: night\n  trigger: state\n'}

assert any(path.endswith("automations.yaml") for path in changes)
```

Finally, because the document was loaded from a file, `save()` knows its origin
and does the same selective write with no arguments, returning the list of files
it wrote:

```python
written = doc.save()
# ['.../automations.yaml']

assert all(path.endswith("automations.yaml") for path in written)
```

:::tip[Only what changed is written]
All three paths share the same rule: an included file that you did not modify is
never rewritten. That keeps timestamps stable, diffs small, and version control
quiet, even across a configuration split over hundreds of files.
:::

Writing back holds the same boundary, with a check before the write. When a
directory was replaced by a symlink since the load and an included file would now
land outside the include directory, `dump_includes()` and `save()` raise `YAMLRocksIncludeConfinementError`
before anything is written. `dump_includes_map()` writes nothing and does not
check: it reports the paths the files were read from. See
[security](/reference/security/) for what the check covers.

A `secrets.yaml` is written the same way when you edit inside the content of a
mapping or list `!secret`: the edit goes to the file the secret came from, and
the directive stays. `dump_includes_map()` lists a `secrets.yaml` only when a
secret in it was edited, unless the document also reads that file with
`!include`. See
[secrets and environment variables](/guides/round-trip/#secrets-and-environment-variables).

### Directory includes

The files an `!include_dir_*` directive reads are written back the same way. An
edit inside the content of one of them lands in that file, which keeps its
comments and its own `%YAML`, `%TAG` and `---` lines. The other files in the
directory are left alone.

```python
import os
import tempfile
import yamlrocks

config = tempfile.mkdtemp()
os.mkdir(os.path.join(config, "lights"))

with open(os.path.join(config, "configuration.yaml"), "wb") as handle:
    handle.write(b"light: !include_dir_named lights\n")
with open(os.path.join(config, "lights", "kitchen.yaml"), "wb") as handle:
    handle.write(b"# Above the counter\nbrightness: 80\n")
with open(os.path.join(config, "lights", "porch.yaml"), "wb") as handle:
    handle.write(b"brightness: 40\n")

doc = yamlrocks.load(
    os.path.join(config, "configuration.yaml"),
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES,
)
doc["light"]["kitchen"]["brightness"] = 100

written = doc.save()
# ['.../lights/kitchen.yaml']

assert [os.path.basename(path) for path in written] == ["kitchen.yaml"]
assert open(os.path.join(config, "lights", "kitchen.yaml"), "rb").read() == (
    b"# Above the counter\nbrightness: 100\n"
)
```

What a file holds of the directory's content depends on the directive:

| Directive                  | Each file holds          | What rewrites the file                             |
| -------------------------- | ------------------------ | -------------------------------------------------- |
| `!include_dir_named`       | the value under its stem | an edit inside the value, or replacing it          |
| `!include_dir_list`        | one entry per document   | an edit inside one of its entries                  |
| `!include_dir_merge_named` | the keys of its mapping  | an edit inside one of its keys, or removing one    |
| `!include_dir_merge_list`  | the entries of its list  | an edit inside one of its entries, or removing one |

Some edits have no single file to go to. A key added to or removed from an
`!include_dir_named` directory would mean creating or deleting a file. An entry
added to or removed from an `!include_dir_list` would move documents between
files. A key or entry added to a merged directory could go into any of its files.
YAMLRocks does not guess: `save()`, `dump_includes()` and `dump_includes_map()`
raise `YAMLRocksIncludeError`, naming the directory, before anything is written.
The root document still emits the directive, so `to_yaml()` keeps working. A key
or entry you add and then remove again leaves nothing behind: the directory
writes back as if you never touched it.

Replacing the whole value of a directory include is a different edit, and it works
the way replacing any `!include` does: the new value is written inline, in place
of the directive, in the file that holds it. The directive is gone, and the files
the directory holds are left as they are, no longer part of the configuration.

```python
doc["light"] = {"porch": {"brightness": 10}}

written = doc.save()
# ['.../configuration.yaml']

assert open(os.path.join(config, "configuration.yaml"), "rb").read() == (
    b"light:\n  porch:\n    brightness: 10\n"
)
assert open(os.path.join(config, "lights", "porch.yaml"), "rb").read() == (
    b"brightness: 40\n"
)
```

## A note on absolute paths

Real Home Assistant configurations live under a fixed root such as `/config`. The
blocks below show the typical shape against that root. They are marked to skip
execution because that path does not exist in the docs sandbox; the runnable
examples above use a temporary directory to prove the same behavior.

<!-- verify: skip -->

```python
import yamlrocks

# Read a real split configuration.
data = yamlrocks.load("/config/configuration.yaml", option=yamlrocks.OPT_INCLUDES)

# Edit and write back only the changed include files.
doc = yamlrocks.load(
    "/config/configuration.yaml",
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_INCLUDES,
)
doc["automation"][0]["trigger"] = "state"
yamlrocks.dump_includes(doc, include_dir="/config")
```

## Performance

For configurations split across hundreds of files, native include resolution is
about **3x faster** than a PyYAML `!include` constructor on the C loader
(`CSafeLoader`), and about **19x faster** than the same constructor on the
pure-Python `SafeLoader`, because the work happens in Rust without going back
into Python for every file. See
[performance](/guides/performance/) for the full benchmarks.

## See also

- [Round-trip editing](/guides/round-trip/): the editing model behind writable includes.
- [Loading YAML](/guides/loading/): the parsing entry points and options.
- [Annotated mode](/guides/annotated/): track which file each node came from.
- [Home Assistant recipe](/recipes/home-assistant/): includes in a real config.
- [API reference](/reference/api/) and [options](/reference/options/).
