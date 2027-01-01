---
title: Round-trip editing
description: Edit YAML in place while preserving comments, anchors, and formatting byte for byte.
---

Most YAML libraries treat a document as a one-way trip: you parse it into plain
Python objects, and any comments, quoting choices, anchors, and blank lines are
gone forever. Re-emitting that data produces a file that no longer looks like the
one a human wrote.

`OPT_ROUND_TRIP` keeps the trip open in both directions. Instead of plain objects
it returns a `YAMLRocksDocument`: a live, editable view over the parsed tree that still
remembers every byte of the original. An unmodified document re-emits exactly
what it parsed, and when you change a value, only that value moves. Every comment,
quote, and blank line around it stays put.

```python
import yamlrocks

source = b"""\
# Application config
name: my-app   # the service name
version: 1.0.0
"""

doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

# Nothing touched yet: the output is byte-for-byte identical to the input.
assert doc.to_yaml() == source

doc["version"] = "2.0.0"

print(doc.to_yaml().decode())
# # Application config
# name: my-app   # the service name
# version: 2.0.0
```

The `# Application config` header and the `# the service name` inline comment
survive the edit, and `version` carries its new value. This is the core promise
of round-trip mode: edits are surgical.

:::tip[When to reach for round-trip mode]
Use it whenever a human also edits the file: configuration editors, migration
tools, linters that auto-fix, or anything that writes a user's YAML back to disk.
For pure data interchange where formatting does not matter, plain
[`loads`](/guides/loading/) is smaller and faster.
:::

## Byte-for-byte for unmodified documents

A freshly parsed document that you have not modified re-emits the bytes it came
from. That includes anchors and aliases, quoting styles, and block scalars:

```python
import yamlrocks

original = b"base: &b\n  x: 1\nuse: *b\n"
doc = yamlrocks.loads(original, option=yamlrocks.OPT_ROUND_TRIP)

assert doc.to_yaml() == original
```

This makes round-trip mode safe to drop into a save pipeline: loading and saving a
file the user did not change leaves it untouched, so version control stays quiet
and diffs stay meaningful.

:::note[Byte fidelity is a UTF-8 guarantee]
The byte-for-byte promise is for UTF-8 input, which is what real configuration
files use. YAMLRocks still reads UTF-16 and UTF-32 (the YAML spec requires it,
detected by a byte order mark or the leading-byte pattern), but it decodes to
text internally and re-emits as UTF-8. So loading a UTF-16 file gives you the
right data, but re-emitting it produces the same text encoded as UTF-8, not the
original UTF-16 bytes. Convert a file to UTF-8 first if you need byte-for-byte
round-trip editing of it.
:::

## Reading values

A `YAMLRocksDocument` reads like the mapping it wraps. Scalar access returns plain Python
values; mappings and sequences return live views (more on those below):

```python
import yamlrocks

doc = yamlrocks.loads(b"name: my-app\nport: 8080\n", option=yamlrocks.OPT_ROUND_TRIP)

doc["name"]  # 'my-app'
doc.get("missing", 0)  # 0  (default, like dict.get)
"port" in doc  # True
len(doc)  # 2
doc.keys()  # ['name', 'port']
list(doc)  # ['name', 'port']
doc.items()  # [('name', 'my-app'), ('port', 8080)]
```

| Operation    | Method                       | Returns                                 |
| ------------ | ---------------------------- | --------------------------------------- |
| Index access | `doc[key]`                   | a value or a `YAMLRocksDocumentView`    |
| Safe access  | `doc.get(key, default=None)` | a value or the default                  |
| Membership   | `key in doc`                 | `bool`                                  |
| Length       | `len(doc)`                   | number of top-level keys                |
| Iteration    | `for key in doc`             | the keys (the items, for a sequence)    |
| Keys         | `doc.keys()`                 | a `list` of keys                        |
| Values       | `doc.values()`               | a `list` of values, as `doc[key]` reads |
| Items        | `doc.items()`                | a `list` of `(key, value)` tuples       |

A sequence (the document, or a view of one) takes an index the way a `list`
does: `doc[-1]` is the last item, and an index past either end raises
`IndexError`. Reading, assigning, and deleting all accept a negative index, and
so does a sequence step in a `locate()` path. A stream of several documents
takes one too, to pick a document: `doc[-1]` is the last one. `locate()` has no
document step; it always reads the first document.

To get a plain snapshot with no formatting attached, call `to_dict()`. It returns
an ordinary `dict` (recursively), which is handy for comparisons, JSON
serialization, or handing data to code that does not care about layout:

```python
doc.to_dict()  # {'name': 'my-app', 'port': 8080}
```

### Keys are values, not spellings

A key means what it reads as, exactly as in the `dict` that `to_dict()` returns.
So `"1"` (quoted) and `1` (plain) are two different keys, `~` and `null` are
`None`, and `yes` is `True` under YAML 1.1 while it stays the string `"yes"`
under the 1.2 default. Reads, `get()`, `in`, writes, deletes, and the node
cursor all address entries this way:

```python
doc = yamlrocks.loads(b'"1": a\n1: b\n~: c\n', option=yamlrocks.OPT_ROUND_TRIP)

doc["1"]  # 'a'
doc[1]  # 'b'
doc[None]  # 'c'
"1" in doc  # True
doc[1] = "z"
doc.to_yaml()  # b'"1": a\n1: z\n~: c\n'
```

When a mapping repeats a key, the last entry wins, the same one `loads()` keeps.

This covers scalar and null keys, and an alias used as a key: `*k : 1` with
`&k a` is the key `"a"`, as it is in `to_dict()`.

A collection used as a key (`? [a, b]`) is the tuple `to_dict()` keys it by, and
that tuple addresses its entry. A mapping reads as a tuple of its pairs, so
`{a: 1}` is `(("a", 1),)`:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"? [a, b]\n: 1  # pair\n? {a: 1}\n: {x: 1}\n", option=yamlrocks.OPT_ROUND_TRIP
)

doc["a", "b"]  # 1
("a", "b") in doc  # True
doc[(("a", 1),)]["x"] = 2
doc.to_yaml()  # b'? [a, b]\n: 1  # pair\n? {a: 1}\n: {x: 2}\n'
```

Assigning replaces the value and leaves the key as it is written. Deleting
removes the entry. A tuple cannot _add_ an entry, though: it does not say
whether the key is a sequence or a mapping. Assigning to a tuple the mapping has
no entry for raises `TypeError`, also when a merge key brings that key in.

`items()` and `values()` give a live view for a collection under such a key, as
they do for any other, so a change through it is written back. `locate()` takes
only strings and indices, while `walk()` lists these entries with the tuple in
their path.

A quoted `"<<"` is the string `<<`, while a plain `<<` (or a key tagged
`!!merge`) is a merge directive, so `doc["<<"]` reaches the literal key when the
mapping has one, of its own or through a merge key, and the merge directive
only when it does not. A literal `"<<"` a merge brings in behaves like any other
merged key: assigning it adds an override, and deleting it raises.

Without a literal, `doc["<<"]` reads what `to_dict()` keeps under `"<<"`: the
part of a merge value that does not merge (`<<: [x, {a: 1}]` keeps `['x']`),
collected into a list when several merge values leave something. A value
collected like that has no single node, so it reads as a snapshot. Assigning
`doc["<<"]` then adds a literal `"<<"`. Deleting it removes every merge
directive of the mapping's own when the value is the mapping's own, and raises
when the value comes in through a merge, like any other merged key.

## Deep edits write through

Indexing into a nested mapping or sequence returns a `YAMLRocksDocumentView`: a live proxy
onto that node rather than a detached copy. Assigning through a view writes back
into the document, so deep edits stick:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"server:\n  host: localhost\n  ports:\n    - 80\n    - 443\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["server"]["host"] = "example.com"
doc["server"]["ports"][1] = 8443

print(doc.to_yaml().decode())
# server:
#   host: example.com
#   ports:
#     - 80
#     - 8443
```

A `YAMLRocksDocumentView` offers the same navigation surface as the `YAMLRocksDocument` itself
(indexing, `get`, `in`, `len`, `keys`), plus a few methods for inspecting the
slice it points at:

```python
view = doc["server"]

view.to_dict()  # {'host': 'example.com', 'ports': [80, 8443]}
view.unwrap()  # same plain dict/list snapshot
view.keys()  # ['host', 'ports']
```

:::note[Views are windows, not copies]
A `YAMLRocksDocumentView` stays attached to its parent `YAMLRocksDocument`. Read through it to
inspect a sub-tree, and assign through it to edit in place. When you want a
detached, formatting-free copy instead, call `unwrap()` or `to_dict()`. Assigning
the view itself writes [a copy with its formatting](#copying-and-moving-a-part).
:::

### Reading through aliases and merge keys

A view reads an alias as the anchored node it refers to, and a mapping with a
merge key (`<<`) as having the keys it merges in, exactly as `to_dict()` does.
An explicit key wins over a merged one, and an earlier merge source over a later
one:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"base: &x {v: 1}\nref: *x\nm: {<<: *x, w: 2}\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["ref"]["v"]  # 1
doc["m"]["v"]  # 1
doc["m"].keys()  # ['v', 'w']
len(doc["m"])  # 2
```

A write through an alias raises `ValueError` and changes nothing. It would
land in the anchored definition, and so change every other alias of it too:

<!-- verify: raises ValueError -->

```python
doc["ref"]["v"] = 2
```

To change the shared value, edit the definition itself (`doc["base"]["v"] = 2`).
To give one alias a value of its own, [`detach()`](#detaching-an-alias) it
first.

A mapping with a merge key takes writes of its own. Assigning a key it only
has through the merge adds that key to the mapping, an override that wins over
the merged value, the way an explicit key does in `to_dict()`. The mapping
merged in stays as it is:

```python
doc["m"]["v"] = 5
doc.to_yaml()
# b'base: &x {v: 1}\nref: *x\nm: {<<: *x, w: 2, v: 5}\n'
```

Deleting a key the mapping only has through the merge raises `ValueError`:
there is no entry of its own to delete. A write into a value the merge brings
in (`doc["m"]["nested"]["k"] = 1`, with `nested` merged in) raises too, as it
would land in the mapping merged in; assign the whole key instead.

### Copying and moving a part

Assign a view, a node cursor, or a whole document, and an independent copy of it
is written at the new place, with its comments, tags, quotes, and the text of
its numbers:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# Where we test\n"
    b"staging:  # shared box\n"
    b"  host: 'test.local'  # internal\n"
    b"  mask: 0x1F\n"
    b"port: 80\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["production"] = doc["staging"]
doc["production"]["host"] = "example.com"

print(doc.to_yaml().decode())
# # Where we test
# staging:  # shared box
#   host: 'test.local'  # internal
#   mask: 0x1F
# port: 80
# # Where we test
# production:  # shared box
#   host: 'example.com'  # internal
#   mask: 0x1F
```

The original stays, and an edit to one of the two does not change the other. So a
move is a copy and a delete:

```python
doc["test"] = doc["staging"]
del doc["staging"]

list(doc)  # ['port', 'production', 'test']
```

It works for every way to write a value: `doc[key] = ...`, `node.value = ...`,
`append`, `insert`, `extend`, and inside a plain list or dict. The copy is made
before the old value goes, so a part can be wrapped in something new:

```python
doc = yamlrocks.loads(
    b"hosts:\n  - web\nsteps:\n  - name: 'Build'  # quoted\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)
doc["steps"] = [{"when": "tagged", "run": doc["steps"]}]

print(doc.to_yaml().decode())
# hosts:
#   - web
# steps:
#   - when: tagged
#     run:
#       - name: 'Build'  # quoted
```

Reading a scalar gives its plain value, so `doc["b"] = doc["a"]` copies just that
value when `a` is a scalar. Assign `doc.node["a"]` to bring its quotes and
comments along. When you want the data without how it was written, assign
`to_dict()` of a view or `.value` of a cursor.

**Comments.** To a new key or a new list item, the comment above the original and
the one behind it come along. For the first key of a mapping that is up to the
nearest blank line above it, so the header of the file stays where it is. A key
that exists keeps its own comments, and only the ones inside the copy come along.

**Layout.** The copy gets the indentation and the line endings of its new place.
Inside a flow collection (`[...]`, `{...}`) it is written in flow style, as no
block can stand there.

**Anchors and aliases.** An alias stays `*name` where that name stands for the
same definition: below it, in the same document. Everywhere else its value is
written out. An anchor inside the copied part is dropped from the copy, and the
aliases to it in the copy are written out.

**Includes and secrets.** An `!include`, `!secret`, or `!env_var` stays the
directive it is. Where it could mean something else, the assignment raises
`YAMLRocksIncludeError` and changes nothing: an `!include` copied to a file in
another folder, a `!secret` where a nearer `secrets.yaml` could answer, or a
document that was loaded without the option that reads it. A part of what a
`!secret` holds raises too: no directive stands for a part, and it is never
written out as plain text.

```python
import yamlrocks

base = yamlrocks.loads(
    b"base: &b {retries: 3}\nuse: [*b]\n", option=yamlrocks.OPT_ROUND_TRIP
)
other = yamlrocks.loads(b"name: app\n", option=yamlrocks.OPT_ROUND_TRIP)

base["same"] = base["use"]
other["copied"] = base["use"]

base.to_yaml()
# b'base: &b {retries: 3}\nuse: [*b]\nsame: [*b]\n'
other.to_yaml()
# b'name: app\ncopied: [{retries: 3}]\n'
```

A copy between two documents reads the same in both: a `yes` that is a boolean in
a YAML 1.1 document is written as `true` in a 1.2 one. A date only goes where
dates are read, and raises `TypeError` elsewhere, as [an assigned
date](#assigning-a-date) does. A view or cursor cannot be a mapping key, which is
plain data, and an object that holds several documents is no one value: both
raise `TypeError`.

### Assigning the value it already has

A number, a boolean, a null, or a date can be written in more ways than one:
`0x1F` is `31`, and `1.50` is `1.5`. Assigning the value that is already there
keeps the text in the file, so code that writes every field back changes only
what is different. Another value gets the normal spelling:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"mask: 0x1F\nratio: 1.50\nstep: 0x10\n", option=yamlrocks.OPT_ROUND_TRIP
)

for key in doc.keys():
    doc[key] = doc[key]
doc["step"] = 32

doc.to_yaml()
# b'mask: 0x1F\nratio: 1.50\nstep: 32\n'
```

Only an equal value of the same type counts: `1`, `1.0` and `True` are three
different ones, and so are `0.0` and `-0.0`. What a text in the file stands for
depends on how the document reads it: `010` is `8` under YAML 1.1. In an included
file that reads under another YAML version on its own, the text stays only when
it is that value there too. An empty value (`key:`) has no text to keep, so
`None` over it follows the null style of the document.

In a mapping or list you assign as a whole, the text stays where the same key or
the same index gets the value it already has:

```python
doc = yamlrocks.loads(
    b"limits:\n  mask: 0x1F\n  ratio: 1.50\n", option=yamlrocks.OPT_ROUND_TRIP
)

limits = doc["limits"].to_dict()
limits["ratio"] = 2.5
doc["limits"] = limits

print(doc.to_yaml().decode())
# limits:
#   mask: 0x1F
#   ratio: 2.5
```

Comments, tags and anchors inside such a mapping or list go with the old one.
Assign to the entry itself (`doc["limits"]["ratio"] = 2.5`) to keep them.

### A string over a quoted string

A string you assign over a quoted one keeps its quotes, single or double, where
they can hold the new text. Over an unquoted string it is quoted only when it has
to be:

```python
import yamlrocks

doc = yamlrocks.loads(
    b'name: "app"\nmode: \'dev\'\nport: "8080"\nhost: local\n',
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["name"] = "web"
doc["mode"] = "it's live"
doc["port"] = 8443
doc["host"] = "remote"

print(doc.to_yaml().decode())
# name: "web"
# mode: 'it''s live'
# port: 8443
# host: remote
```

As `port` shows, only a string takes the quotes: a number stays a number. Single
quotes cannot hold a control character, so a text with one gets double quotes. A
text with a line break becomes [a block](#a-text-over-more-lines), unless the
old one was in double quotes and had a line break as well (`"a\nb"`). A
[`YAMLRocksScalar`](/reference/api/#yamlrocksscalar) with a style is written in
that style.

Assigning the string that is already there leaves it as it is written, escapes
included. In a mapping or list you assign as a whole, both go by the string that
was under the same key or index.

### Assigning a date

A document loaded with [`OPT_TIMESTAMPS`](/reference/options/#timestamps) (or
`OPT_PYYAML_COMPAT`) reads a plain date as a `date` or `datetime`, and takes one
back:

```python
import datetime
import yamlrocks

doc = yamlrocks.loads(
    b"released: 2024-01-15  # first stable\n",
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_TIMESTAMPS,
)

doc["released"] = datetime.date(2024, 2, 1)

print(doc.to_yaml().decode())
# released: 2024-02-01  # first stable
```

Without the option the document reads a date as a string, so assigning a `date`
raises `TypeError`. Assign its `isoformat()` if a string is what you want.

:::caution[One document, one writer at a time]
A round-trip document is not locked for concurrent use. Python code that runs
while a key or value is converted (its `__eq__`, `__index__`, or `__float__`)
may read the document freely. If that code changes the document, its own edit
stands, and the call it ran inside raises `RuntimeError` and changes nothing,
since what it was about to do may no longer fit. A write that overlaps another
call on the same document, from another thread for example, is a conflict:
either side can raise `RuntimeError`. Any number of threads can read at the same
time. Guard a document that threads share and write to with a lock, or give
each thread its own.
:::

### Secrets and environment variables

A value that a [`!secret` or `!env_var`](/guides/tags/#config-tags-includes-secrets-and-environment-variables)
resolved to reads as plain data, and the document keeps the directive.
Assigning the value it already has changes nothing, so code that writes every
field back does not put a secret in the file. A different value replaces the
directive:

```python
import os
import yamlrocks

os.environ["DB_PASSWORD"] = "hunter2"
os.environ["DB_USER"] = "admin"

doc = yamlrocks.loads(
    b"user: !env_var DB_USER\npassword: !env_var DB_PASSWORD\n",
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_ENV_VAR,
)

doc["user"] = "deploy"
doc["password"] = doc["password"]  # still the directive

doc.to_yaml()
# b'user: deploy\npassword: !env_var DB_PASSWORD\n'
```

Only an equal value of the same type counts as the value it has: `1`, `1.0`,
`True` and `"1"` are four different ones. A mapping or list is compared all the
way down, and the order of the keys does not matter.

A mapping or list that has directives inside it can be assigned as a whole. A
directive stays, at any depth, where the same key or the same index gets the
value it already has. Everything else is written as you assign it:

```python
doc = yamlrocks.loads(
    b"database:\n  user: !env_var DB_USER\n  password: !env_var DB_PASSWORD\n",
    option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_ENV_VAR,
)

database = doc["database"].to_dict()
database["user"] = "deploy"
doc["database"] = database

print(doc.to_yaml().decode())
# database:
#   user: deploy
#   password: !env_var DB_PASSWORD
```

:::caution[A value you assign somewhere else is written plain]
The value you read does not remember the secret it came from. It is written as
plain text when you assign it to anything but the directive it came from:

- Another key: `doc["copy"] = doc["password"]`.
- Another place in a list. Taking an item out and adding it again moves it, and
  a list you assign with a new item in front shifts every item behind it.
  Items that keep their index keep their directive.
- An alias of the secret (`*name`), or a key that a merge key (`<<`) brings in.
  That includes the ones inside a mapping or list you assign as a whole.
- In place of an `!include`, or of a mapping or list that has the `!include`
  inside it: the secrets in the included file are written plain. Assign inside
  the included content instead.

:::

A `!secret` can hold a mapping or a list, and you can edit inside that content.
The document keeps the directive, and `to_yaml()` never shows the content. The
edit goes to the `secrets.yaml` the value came from when you call `save()` or
`dump_includes()`:

```python
import os
import tempfile

config = tempfile.mkdtemp()
main_path = os.path.join(config, "configuration.yaml")
secrets_path = os.path.join(config, "secrets.yaml")

with open(main_path, "wb") as handle:
    handle.write(b"database: !secret database\n")
with open(secrets_path, "wb") as handle:
    handle.write(
        b"# Shared\napi_key: abc\ndatabase:\n  user: admin # local\n  port: 5432\n"
    )

doc = yamlrocks.load(main_path, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_SECRETS)
doc["database"]["port"] = 5433

written = doc.save()
assert [os.path.basename(path) for path in written] == ["secrets.yaml"]

print(doc.to_yaml().decode())
# database: !secret database

print(open(secrets_path).read())
# # Shared
# api_key: abc
# database:
#   user: admin # local
#   port: 5433
```

Only the entry you edited changes. The other entries, the comments and the
layout of `secrets.yaml` stay as they are. A file written as one flow mapping
(`{a: 1, b: 2}`) is a single value, so adding or removing a key can change the
spacing in all of it.

- A secret used in several places is written once. Places you did not edit do
  not matter, and read the old value until you load again. Two places with
  different edits raise `YAMLRocksIncludeError`.
- A secret written with an alias (`*name`), also one a merge key takes
  (`<<: *base`), cannot be edited inside: what you edit may belong to another
  entry. Saving raises
  `YAMLRocksIncludeError`. So does an edit that breaks an alias somewhere else
  in `secrets.yaml`. Nothing is written then.
- An anchor inside the secret that an alias further down in `secrets.yaml`
  uses has to stay on its node. Editing inside that node is fine. Replacing
  the node, or moving the anchor to another one, raises
  `YAMLRocksIncludeError`.
- An alias you add inside a secret has to name an anchor inside that same
  secret, above it. One that names an anchor elsewhere raises
  `YAMLRocksIncludeError`: the file and the document order the secrets in
  their own way, so it could mean something else in the file.
- When another program changed or removed `secrets.yaml` since the load, saving
  raises `YAMLRocksIncludeError` and writes no file at all. Load the document
  again and repeat the edit. The file is not locked: a program that writes it
  in the moment between that check and the write still loses its change.
- Assigning a whole new value to the key replaces the directive in the document,
  and leaves `secrets.yaml` alone.
- With `OPT_UPGRADE_1_1`, a `secrets.yaml` you did not edit is not rewritten,
  as other documents may read it too.

An `!env_var` is always a string and has no file, so there is nothing to edit
inside it.

### A text over more lines

A string with a line break in it goes in as a literal block (`|`) wherever one
can stand, the same block [`dumps()`](/guides/dumping/) writes for it, with the
chomping indicator its line breaks need. It works the same for item
assignment, new keys, `append`, `insert`, `extend`, and the strings inside a
`dict` or `list` you assign:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"motd: Welcome  # shown at login\nport: 8080\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)
doc["motd"] = "Welcome\nback\n"

print(doc.to_yaml().decode())
# motd: |  # shown at login
#   Welcome
#   back
# port: 8080
```

A string over a block scalar keeps that style where it can. Over `|` it stays
`|`, even when it fits on one line. Over `>` it stays `>` as long as it has no
line break inside, and becomes `|` when it does, since `>` would fold those
lines into one:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"notes: |\n  one\n  two\nsummary: >\n  a long\n  line\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)
doc["notes"] = "just one"
doc["summary"] = "first\nsecond\n"

print(doc.to_yaml().decode())
# notes: |-
#   just one
# summary: |
#   first
#   second
```

Where a block cannot stand, the string is double-quoted, as before: inside a
flow collection (`[a, b]`), as a key, and for a text a block cannot hold as it
is, like one that starts with a blank or holds a `\r`, a control character, or a
NEL, LS, or PS (see [Unicode line separators](/guides/dumping/#unicode-line-separators)).
An empty string is `""`. The node's `style` tells which one was written. To
pick the style yourself, assign a
[`YAMLRocksScalar`](/reference/api/#yamlrocksscalar) with one; a number or any
other value over a block scalar is written as it always is.

## Adding keys

Assigning a key the mapping does not have yet adds it, below its last entry and
in the column of its other keys. In a block mapping, only the new lines are new:
the rest of the file keeps its exact text. A few places rebuild the document
instead, like a key added to a flow mapping (`{a: 1}`), or below an explicit
`? key` or a `|+` text; see
[what is preserved](#what-is-preserved-and-one-thing-that-normalizes). A new
mapping or list is laid out the way the file
lays out its own, as far as the first ones in it show: as far indented, and
with the dashes of a list in the column of its key or a step in:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"server:\n    host: localhost   # keep me\n    ports:\n        - 80\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["server"]["tls"] = {"cert": "/etc/cert.pem", "protocols": ["TLSv1.3"]}

print(doc.to_yaml().decode())
# server:
#     host: localhost   # keep me
#     ports:
#         - 80
#     tls:
#         cert: /etc/cert.pem
#         protocols:
#             - TLSv1.3
```

A file with no nested mapping or list to go by gets two spaces, and dashes in
the column of their key.

## Inserting a key next to another

Assigning puts a new key below the last one. `insert(key, value, before=k)` or
`after=k` puts it next to the key `k` instead, as a new line in the column of
the other keys. A key inserted before the first one goes right above it, below
the comments and blank lines over it. Before any other key, it goes right below
the entry above, so the comments over `k` stay with `k`. It works on a mapping
view, and on a document whose root is a mapping:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# service\nname: my-app   # the service\n\n# where it listens\nport: 8080\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.insert("version", "2.0.0", after="name")
doc.insert("kind", "web", before="name")

print(doc.to_yaml().decode())
# # service
# kind: web
# name: my-app   # the service
# version: 2.0.0
#
# # where it listens
# port: 8080
```

Name exactly one neighbour: none, or both, raise `TypeError`, as does
`before=` or `after=` on a list. A neighbour the mapping does not have raises
`KeyError`, and so does a key it only has through a merge key (`<<`): it has no
entry of its own to put the new key next to. `before="<<"` names the merge key
itself. A key the mapping has already raises `ValueError`; assign to it to
change its value. What counts is the key as YAML writes it, not how Python
compares it: `1.0` and `True` are the key `1` already there, the text `"1"` is
a new one. A key it only has through a merge key can be inserted: like
an assignment, that adds an override. A handle on an entry follows it when a
key is inserted in front of it.

In a mapping that starts on the line of a list dash (`- name: x`), a new first
key takes the dash line, and the old first key moves to a line of its own. A
flow mapping (`{a: 1}`) gets the key in its place too, but its document is
rebuilt, as for a key assigned to one.

## Adding and removing list items

A list in the document grows and shrinks like a Python `list`: `append`,
`insert`, `extend`, and `pop` work on a sequence view, and on a document whose
root is a sequence. Each new item is a new line in the column of the other
dashes, right below the item before it. A new first item goes right above the
old first one, below the comments and blank lines over it. The rest of the file
keeps its exact text:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"hosts:\n  - alpha   # primary\n\n  # backups\n  - beta\nport: 80\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["hosts"].append("gamma")
doc["hosts"].insert(0, "omega")

print(doc.to_yaml().decode())
# hosts:
#   - omega
#   - alpha   # primary
#
#   # backups
#   - beta
#   - gamma
# port: 80
```

`pop` removes an item, the last one by default, and returns it as plain data.
Its lines go the way a deleted item's go:

```python
print(doc["hosts"].pop())
# gamma
```

A flow list (`[a, b]`) takes a new item between its commas, with the separator
its items have between them: `[a,b]` becomes `[a,b,c]`, and `[ a, b ]` keeps the
spaces inside its brackets. Where its items differ in that, a new one gets `, `.
A flow list laid out an item to a line gets a new item on a line of its own, in
the column of the others, with the comma after it that the list's items have. So
does one whose first item is on the line of its bracket (`[a,` with `b]` below). A
removed item takes the separator next to it along, or its own lines, and taking
out the last one leaves `[]`, or `[ ]` where the brackets had spaces inside. The
comments behind and inside the list stay:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"ports: [80,443]   # public\nhosts: [\n    alpha,   # primary\n    beta\n  ]\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["ports"].append(8080)
doc["ports"].pop(0)
doc["hosts"].append("gamma")

print(doc.to_yaml().decode())
# ports: [443,8080]   # public
# hosts: [
#     alpha,   # primary
#     beta,
#     gamma
#   ]
```

These methods are for lists: on a mapping they raise `TypeError`, unless it is
`insert` with `before=` or `after=`. So does `insert` with an index that is no
integer. `pop` on an empty list, or
with an index past its end, raises `IndexError`. Assigning one past the end
(`doc["hosts"][4] = "x"`) stays an `IndexError` too; `append` is how a list
grows. A handle on an item follows it when an item is inserted in front of it,
and goes stale once `pop` takes the item.

A view or cursor among the new items is [copied](#copying-and-moving-a-part) with
its comments and quotes, and so are the items of a sequence view or cursor given
to `extend`. To copy many items that hold aliases within one document, give them
to one `extend`: every separate `append` looks through the document again to see
what its aliases stand for.

## Deleting keys

`del` removes a mapping key or a sequence item. Its lines go, together with the
comments and blank lines right above it. The rest of the file keeps its exact
text: the document header, the other keys, and their comments. Comments above
the first entry stay, as they open the mapping or the list:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# app config\nname: my-app   # the service\ndebug: true\nport: 8080\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

del doc["debug"]

print(doc.to_yaml().decode())
# # app config
# name: my-app   # the service
# port: 8080
```

Deletes write through a `YAMLRocksDocumentView` too, so a nested key can be removed
in place:

```python
doc = yamlrocks.loads(
    b"server:\n  host: localhost  # keep me\n  debug: true\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

del doc["server"]["debug"]

print(doc.to_yaml().decode())
# server:
#   host: localhost  # keep me
```

Deleting an absent mapping key raises `KeyError`; an out-of-range sequence index
raises `IndexError`:

<!-- verify: raises KeyError -->

```python
del doc["server"]["missing"]
```

A view or node cursor on a sequence item stays on that item. Deleting an
earlier item moves it up, and the handle follows it there; assigning the item
keeps the handle on the new value. Once the item itself is deleted, the handle
raises `KeyError` (`stale view`, or `stale node` for a cursor), even when
another item now sits at its old index:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"hosts:\n  - alpha\n  - beta  # primary\n  - gamma\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)
beta = doc.node["hosts"][1]

del doc["hosts"][0]

print(beta.value, beta.comment)
# beta primary
```

## Walking the tree

`walk()` flattens the whole document into a list of `(path, value)` pairs, where
each path is a tuple of keys and indices leading to a leaf value. It is the
quickest way to scan every scalar, for example to validate values or collect the
locations you want to change:

```python
import yamlrocks

doc = yamlrocks.loads(b"name: app\nport: 8080\n", option=yamlrocks.OPT_ROUND_TRIP)

doc.walk()
# [(('name',), 'app'), (('port',), 8080)]
```

Sequence elements appear with integer indices in their path, so nested structures
flatten predictably:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"server:\n  host: localhost\n  ports:\n    - 80\n    - 443\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["server"].walk()
# [(('host',), 'localhost'), (('ports', 0), 80), (('ports', 1), 443)]
```

An alias is a single leaf holding the value it refers to. As in `to_dict()`, every
alias of one anchor gives the same object, not a copy, so changing that value in
place changes it at each of those paths:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"a: &x {k: 1}\nb: *x\nc: [*x]\n", option=yamlrocks.OPT_ROUND_TRIP
)

leaves = dict(doc.walk())
leaves[("b",)] is leaves[("c", 0)]
# True
```

`walk()` lists the same data `to_dict()` gives, so merge keys are applied. What a
merge brings in is a leaf too, whole, as an alias is:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"base: &b {host: a, db: {name: x}}\nprod:\n  <<: *b\n  port: 1\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc["prod"].walk()
# [(('host',), 'a'), (('db',), {'name': 'x'}), (('port',), 1)]
```

`name` is listed where it is written, at `('base', 'db', 'name')`. That is also
the place to change it: assigning to a path a merge brings in adds an override to
the mapping that merges, as `doc["prod"]["host"] = "b"` would.

## Source locations with `range()`

Every `YAMLRocksDocument` and `YAMLRocksDocumentView` can report the span of source text it covers.
`range()` returns a four-tuple `(start_line, start_col, end_line, end_col)`, all
1-based, which is exactly what you need to underline a node in an editor or point
a user at a problem:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# header\nname: app  # inline\nport: 8080\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.range()  # (2, 1, 3, 11)
```

The body of this document starts on line 2 (after the header comment) at column 1,
and ends on line 3 at column 11. Views report the span of their own node, so you
can locate any nested value:

```python
doc["name"]  # 'app'
```

For read-only access to line and column on plain objects (without the editing
machinery), see [annotated mode](/guides/annotated/).

## The node cursor: comments, styles, and locations

Item access is deliberately value-shaped: `doc["server"]["port"]` gives you the
plain integer `8080`, not a wrapper. That is what you want most of the time, but
a bare `8080` has nowhere to carry its comment, its line number, or the fact
that it was written in single quotes.

`doc.node` solves that. It is a `YAMLRocksNode` cursor, and unlike item access, indexing a
`YAMLRocksNode` _always_ returns another `YAMLRocksNode` (scalars included), so every piece of
metadata stays reachable down to a single leaf:

```python
import yamlrocks

source = b"""\
# HTTP front end
server:
  host: localhost
  port: 8080  # the http port
  tags: [web, edge]
"""

doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

port = doc.node["server"]["port"]  # a YAMLRocksNode, even though the value is a scalar
port.value  # 8080
port.comment  # 'the http port'   (inline comment, no leading '#')
port.line  # 4                 (1-based)
port.column  # 9
port.style  # 'plain'
doc.node["server"]["tags"].style  # 'flow'
```

### Reading metadata

Every `YAMLRocksNode` exposes the same attributes, whatever it points at:

| Attribute         | Meaning                                                                        |
| ----------------- | ------------------------------------------------------------------------------ |
| `value`           | the resolved Python value (scalar, `dict`, or `list`)                          |
| `key`             | the cursor on the key of this entry, or `None` where there is no key           |
| `comment`         | the inline comment trailing the value, or `None`                               |
| `comment_before`  | the standalone comment line(s) above the node, or `None`                       |
| `comment_after`   | the trailing comment block after the node (a block's foot), or `None`          |
| `line` / `column` | 1-based source position                                                        |
| `file`            | the source file the node came from, or `None` for a string or without includes |
| `style`           | `plain`, `single`, `double`, `literal`, `folded`, `block`, or `flow`           |
| `anchor`          | the node's anchor name (`&name`), or `None`                                    |
| `tag`             | the node's explicit tag (`!!str`, `!custom`), or `None`                        |

Comment text is always bare (no leading `#`, no surrounding whitespace), so you
read and write the words, not the punctuation. A multi-line `comment_before` or
`comment_after` is returned as one string with `\n` between the lines.

`comment` follows YAML, not the shape of the value. When the value is a block
mapping or sequence, the trailing comment goes on the key's own line, and that is
where `comment` reads and writes it:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"servers: # the whole pool\n  - alpha\n  - beta\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["servers"].comment  # 'the whole pool'
doc.node["servers"][0].comment  # None
```

The same holds for a sequence item written under its own dash (`- # note`).

A comment below a block mapping or sequence belongs to it while it is indented
into it. That makes it the `comment_after` of that collection, not the
`comment_before` of the entry that follows:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"env:\n  - A=1\n  # - B=2\n# restart policy\nrestart: always\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["env"].comment_after  # '- B=2'
doc.node["restart"].comment_before  # 'restart policy'
```

A comment at the column of the next entry is written above that entry and
reads as its `comment_before`. The indentation decides, not the spacing: a
blank line above an indented comment leaves it with the collection it is
indented into. A comment below a less indented one stays with that one,
however far it is indented, so a block of commented-out entries is read and
written back as one.

### Writing metadata

`value`, `comment`, `comment_before`, and `comment_after` are writable, and the
change re-emits in the right place:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"# HTTP front end\nserver:\n  port: 8080  # the http port\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

port = doc.node["server"]["port"]
port.value = 8443
port.comment = "now uses TLS"
doc.node["server"].comment_before = "HTTP front end (TLS)"
doc.node["server"].comment_after = "end of server block"

print(doc.to_yaml().decode())
# # HTTP front end (TLS)
# server:
#   port: 8443 # now uses TLS
#   # end of server block
```

A comment, an anchor name, and a tag are written as they are, without escapes.
Text with a character YAML does not allow in a document (a control character
other than a tab or a line break, or U+FFFE or U+FFFF) raises `ValueError`, and
the document stays as it was. An anchor name also cannot hold NEL, LS, or PS
(U+0085, U+2028, U+2029), which a YAML 1.1 parser reads as a line break.

`comment_after` is the counterpart to `comment_before`: it writes a trailing
comment block after a node. On a block mapping or sequence it lands at the
collection's own indent, after its last entry; on a flow collection it lands
above the closing bracket, which spreads the collection over several lines; on
the document root it becomes a comment at the end of the file. Set it to `None`
to remove the block. It applies only to collections and the root: a scalar has
nowhere to place a foot, so setting one there raises `ValueError` instead of
silently dropping it.

Setting `value` keeps the node's comments, anchor, and tag, so editing a value
never silently drops the comment beside it. Set `comment` or `comment_before` to
`None` to remove a comment entirely. The one exception is what sits inside the
brackets of a flow collection: the comments on its entries and the
`comment_after` above its closing bracket are part of the old value, and go with
it. Read `comment_after` first and set it on the new value to carry it over.

:::note[Where "before" comments live]
For a mapping pair, the comment _above_ the line belongs to the key, and
`comment_before` reads and writes it there. The one subtlety is the very first
key of a mapping: a comment above it is also the document's (or sub-tree's)
leading comment, so `doc.node["server"].comment_before` and the parent's own
leading comment are the same text. Setting it replaces that one comment.
:::

A `YAMLRocksDocumentView` exposes the same cursor through its own `.node`, so
`doc["server"].node["port"]` and `doc.node["server"]["port"]` reach the same
node.

### Changing a tag or a style

`tag` and `style` are writable too. A new tag goes into the source in front of
the value, and the data follows it: `!!str` on `2.0` makes it the string
`"2.0"`. A new style on a scalar rewrites only its text. Set `tag` to `None` to
remove it, and `style` to `"auto"` for the style the value gets as a new
value, whatever style is there now (see
[a text over more lines](#a-text-over-more-lines)). Assigning a string over a
quoted or block scalar keeps its style, `auto` does not: on `a: "x"` it gives
plain `x`, and on `a: >\n  x\n` it gives `|`:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"version: 2.0\nport: 8080  # the http port\nmotd: Welcome\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["version"].tag = "!!str"
doc.node["motd"].style = "double"
doc["version"]  # '2.0'

print(doc.to_yaml().decode())
# version: !!str 2.0
# port: 8080  # the http port
# motd: "Welcome"
```

A change that would not read back as the same value is refused with
`ValueError`, and the document stays as it was: `!!bool` on `8080`, `plain` on
the string `"5"` (it would read as a number), `single` on a text with a line
break, or a block style inside a flow collection. In an included file that
reads under another YAML version on its own, the change has to read back the
same both ways. These styles only apply to a scalar, so setting one on a
mapping, a sequence, or an alias raises `TypeError`. Setting the old tag or style
back writes the source exactly as it was, also after a comment changed in
between.

### From flow to block style

A mapping or a sequence takes the style `"block"`. It is then written over lines
of its own, and so is every flow collection inside it:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"""\
web: {image: 'nginx', ports: [80, 443]}  # front end
env: [
  DEBUG=1,  # only in test
  # Set by the host
  TZ,
  ]
""",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["web"].style = "block"
doc.node["env"].style = "block"

print(doc.to_yaml().decode())
# web:  # front end
#   image: 'nginx'
#   ports:
#   - 80
#   - 443
# env:
# - DEBUG=1  # only in test
# # Set by the host
# - TZ
```

Only the layout changes. The data stays the same, and so do the quotes, number
text, tags, anchors, aliases, and comments. The new lines follow the indentation
the document already uses. On a collection that is in block style already, it
converts the flow collections inside, so `doc.node.style = "block"` does a whole
document. The rest of the source stays as it is.

Some things keep their brackets:

- An empty `[]` or `{}`, which has no block form.
- A flow collection used as a key (`[a, b]: 1`).
- An unquoted template placeholder (`{{ name }}`), which YAML reads as two
  mappings.
- The content of an included file. Set the style in that file instead.

Setting `"block"` inside another flow collection raises `ValueError`: set it on
the outermost one. There is no way back: `"flow"` on a block collection raises
`ValueError` too.

An empty value reads its style as `"null"`. Setting `"null"` on a tagged empty
text writes it as no text again: `key: !!str ""` goes back to `key: !!str`.

To put a new value in with its own tag or style, assign a
[`YAMLRocksScalar`](/reference/api/#yamlrocksscalar),
[`YAMLRocksTag`](/reference/api/#yamlrockstag), or a sequence or mapping
descriptor. They work with item assignment, `append`, `insert`, and `extend`
alike, and keep the comment that was there:

```python
import yamlrocks

doc = yamlrocks.loads(b"port: 8080  # the http port\n", option=yamlrocks.OPT_ROUND_TRIP)
doc["port"] = yamlrocks.YAMLRocksScalar("8443", style="single")

doc.to_yaml()
# b"port: '8443'  # the http port\n"
```

## The key of an entry

A cursor stands on a value, so `line`, `range()`, `tag`, and the rest are those of
the value. `key` is the cursor on the key of the same entry:

```python
import yamlrocks

source = b"""\
wifi:
  ssid: home  # upstairs
  !secret psk: s3cret
"""

doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

ssid = doc.node["wifi"]["ssid"]
ssid.range()  # (2, 9, 2, 13)  the value
ssid.key.range()  # (2, 3, 2, 7)  the key
source[ssid.key.offset : ssid.key.end_offset]  # b'ssid'
doc.node["wifi"]["psk"].key.tag  # '!secret'
```

The position covers the key itself, without its tag and anchor, as it does for a
value. The root, a sequence item, and a key have no key: there it is `None`. For a
key a merge key (`<<`) brings in, it is the key where that is written. In a
document with includes, `key.file` is the file the key is in, and `file` the one
the value is in. Comments go with the value: read and set them there.

### Renaming a key

Set the `value` of the key. The entry keeps its place, its value, its comments,
and the quotes around the key:

```python
import yamlrocks

doc = yamlrocks.loads(
    b'"host": a  # primary\nport: 80\n', option=yamlrocks.OPT_ROUND_TRIP
)

doc.node["host"].key.value = "address"
print(doc.to_yaml().decode())
# "address": a  # primary
# port: 80

try:
    doc.node["address"].key.value = "port"
except ValueError as err:
    print(err)
# cannot rename this key to 'port': the mapping has that key already. Delete or rename the other entry first
```

A key elsewhere can read the node you edit, through an alias (`*x : value`) or
because it is a collection the node is in (`? [a]`). Setting `value` or calling
`make_alias` also raises `ValueError` when that would give such a key a name its
mapping has already.

A key can't hold a directive (`!include`, `!secret`, `!env_var`), and neither can
an alias in it stand for one. Both raise `ValueError` too.

The keys `!include_dir_named` gives are the names of the files it read. They can't
be changed here: rename the file instead.

A cursor or view you took under the old name is stale after a rename, and raises
`KeyError`. Take a new one under the new name.

### Every key in the document

Indexing reaches one entry per key, and of a key written twice only the last. To
see every key, walk the snapshot `to_tree()` gives. Its nodes have the same
positions, and a mapping holds its entries as `(key, value)` pairs, in the order
they are written:

```python
import yamlrocks


def keys_of(node):
    """Every key node below `node`, the repeated ones too."""
    if node.kind == "sequence":
        for item in node.value:
            yield from keys_of(item)
    elif node.kind == "mapping":
        for key, value in node.value:
            yield key
            yield from keys_of(key)
            yield from keys_of(value)


doc = yamlrocks.loads(
    b"port: 80\nserver:\n  host: a\nport: 81\n", option=yamlrocks.OPT_ROUND_TRIP
)

for key in keys_of(doc.to_tree()):
    print(key.value, key.range())
# port (1, 1, 1, 5)
# server (2, 1, 2, 7)
# host (3, 3, 3, 7)
# port (4, 1, 4, 5)
```

## Slicing the source

Every node knows where it starts and ends in the source, in bytes and in
characters. Use `offset` and `end_offset` on the source as UTF-8 `bytes`, and
`char_offset` and `end_char_offset` on the source as a `str`:

```python
import yamlrocks

source = "café: 'crème'  # fresh\n"
doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
value = doc.node["café"]

(value.offset, value.end_offset)  # (7, 15)
source.encode()[value.offset : value.end_offset].decode()  # "'crème'"

(value.char_offset, value.end_char_offset)  # (6, 13)
source[value.char_offset : value.end_char_offset]  # "'crème'"
```

The two are the same in a text that is all ASCII, and differ from the first other
character on. The nodes `to_tree()` gives have both as well.

Offsets count from the start of the text you loaded, also for the later documents
of `loads_all`. For a node an `!include` brings in, they count in the file `file`
names. For a `!secret` or `!env_var` they are those of the name behind the tag.
Slice the text exactly as it was loaded:

- Read a file as `str` with `newline=""`. Without it, Python turns `\r\n` into
  `\n`, and every line moves the text one character.
- A UTF-16 or UTF-32 source is read as text first. Its byte offsets are those of
  that text as UTF-8, not of the bytes you passed.
- A byte order mark at the start is a character of the text. Python drops it when
  you decode with `utf-8-sig`, `utf-16` or `utf-32`, so put it back in front
  (`"\ufeff"`). For a UTF-8 source, decoding with `utf-8` keeps it.

:::note[Positions are those of the loaded text]
An edit does not move them. A value or key an edit wrote is nowhere in that text,
and reports line 1, column 1, and an offset of 0. Load the output of `to_yaml()` to get
the positions after an edit.
:::

## Anchors and aliases

Round-trip mode keeps `&anchor` definitions and `*alias` references intact, and
the node cursor lets you find, follow, and detach them.

```python
import yamlrocks

source = b"""\
defaults: &d
  retries: 3
  timeout: 30
prod:
  <<: *d
  timeout: 60
staging: *d
"""

doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
```

### Finding anchors

`YAMLRocksDocument.anchors` maps every anchor name to the list of `YAMLRocksNode`s
that define it, in the order they appear in the source, and a definition's
`aliases` lists the references that point back at it: the basis for "find
usages":

```python
doc.anchors  # {'d': [YAMLRocksNode(mapping)]}
defaults = doc.anchors["d"][0]
defaults.value  # {'retries': 3, 'timeout': 30}
len(defaults.aliases)  # 2  (the `<<: *d` merge and `staging: *d`)
```

The value is a list because the same name can be defined more than once: YAML
lets a document define a name again, and with includes every file has anchors
of its own. The list holds the definitions across files and in source order, so it does not tell you which one a given alias
reads. Ask the definition for its `aliases`, or the alias node for its
`target`, for that:

```python
import yamlrocks

redefined = yamlrocks.loads(
    b"a: &x 1\nb: *x\nc: &x 2\nd: *x\n", option=yamlrocks.OPT_ROUND_TRIP
)

[node.value for node in redefined.anchors["x"]]  # [1, 2]
[len(node.aliases) for node in redefined.anchors["x"]]  # [1, 1]
```

`anchors` and `aliases` do not list every node. An alias used as a key
(`*x : value`) is listed, under the definition it reads as, and so is the value
under a collection used as a mapping key. The collection key itself is left out: its own anchor (`? &x [a]`), an alias standing for it, and
whatever is inside it (`? [*x]`). So an empty `aliases` list does not prove that
an anchor is unused; the edit guards below still see those aliases.

On an alias node, `is_alias` is `True` and `target` is the defining `YAMLRocksNode`, so
you can hop from a use to its definition (and read _its_ comment or line):

```python
staging = doc.node["staging"]
staging.is_alias  # True
staging.target.anchor  # 'd'
```

### Following aliases

Indexing an alias follows it transparently to the anchor it points at, so you can
read straight through a `*alias`:

```python
doc.node["staging"]["retries"].value  # 3
```

Because the alias and its anchor are the _same_ node, an edit made through a
followed alias changes the shared definition, and therefore every use of it:

```python
doc.node["staging"]["retries"].value = 99
doc.node["defaults"]["retries"].value  # 99  (the anchor itself changed)
```

That is usually what you want for shared config. When it is not, detach first.
Item access on a view takes the other side and refuses such a write (see
[Reading through aliases and merge keys](#reading-through-aliases-and-merge-keys)).

The cursor reads the keys a merge key brings in too, and `locate()` follows
aliases and merges both, so a path taken from `to_dict()` data finds where its
value is written. A cursor reached through a merge key reads, but refuses every
change (`value`, comments, `anchor`, `make_alias()`, `detach()`) with
`ValueError`: the node is written in the mapping merged in, and so is the
change. To override a merged value in one mapping only, assign it through item
access (`doc["m"]["v"] = 5`).

### Detaching an alias

`detach()` replaces a `*alias` with an independent deep copy of the anchor it
referenced. The copy keeps the original's styles and comments but carries no
anchor of its own, and any aliases nested inside it are expanded, so editing it
no longer touches the original:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"defaults: &d\n  retries: 3\n  timeout: 30\nstaging: *d\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["staging"].detach()
doc.node["staging"]["retries"].value = 7

print(doc.to_yaml().decode())
# defaults: &d
#   retries: 3
#   timeout: 30
# staging:
#   retries: 7
#   timeout: 30
```

`defaults` keeps its `&d` anchor and its original `retries: 3`; only the
now-independent `staging` block changed. Calling `detach()` on a node that is not
an alias raises `TypeError`.

An `!include` inside the copy is written out in full. A `!secret` or `!env_var`
stays a directive, so its value does not end up in the file. An edit inside the
copy of a secret goes to its `secrets.yaml`, like an edit inside the original.

The copy is written in the file of the alias, and a `!secret` is looked up from
the folder of the file it is in. When a secret from an included file could read
as another secret there, `detach()` raises `YAMLRocksIncludeError` and changes
nothing. The same goes for a secret whose entries an `!include_dir_merge_*`
merged with others, and for a directive whose tag the `%TAG` directives of the
alias's document leave no way to write.

A secret or environment variable that was missing when the document was loaded
stays a directive too. Where `on_missing_secret`, `on_missing_env_var` or one
of the `NOT_FOUND_WARN` options let the load go on, it reads as null, and it is
written as the directive it is, so it resolves once the value is there.

### Creating anchors and aliases

`anchor` is writable, and `make_alias(name)` turns a node into a reference to an
existing anchor. Mark the shared node, then point others at it:

```python
import yamlrocks

doc = yamlrocks.loads(
    b"defaults:\n  retries: 3\nprod:\n  retries: 5\n",
    option=yamlrocks.OPT_ROUND_TRIP,
)

doc.node["defaults"].anchor = "d"  # mark &d
doc.node["prod"].make_alias("d")  # prod: *d

print(doc.to_yaml().decode())
# defaults: &d
#   retries: 3
# prod: *d
```

An alias carries no properties of its own, so `make_alias` drops the node's
anchor and tag: `prod: !custom 5` becomes `prod: *d`, not `prod: !custom *d`
(which YAML rejects). The target keeps its own anchor and tag.
Comments and blank lines stay where they are.

Creation is validated so it can never emit a broken document:

- An anchor name must be **unique**. Assigning a name already used by another
  node raises `ValueError` (the document would otherwise have two `&name`).
- An alias cannot carry an anchor (`&z *x` is not YAML), so setting `anchor`
  on an alias node raises `ValueError`. Set it on the node the alias points
  at (its `target`), or `detach()` the alias first.
- `make_alias` requires the anchor to **already exist and appear earlier** in the
  document; a missing or forward reference raises `ValueError`, because YAML
  resolves an alias only to a prior anchor.
- `make_alias` on a node written as a directive (`!include`, `!include_dir_*`,
  `!secret` or `!env_var`) raises `ValueError` and leaves the document as it
  was: the alias would land in the included file, or as the directive's
  argument, where it cannot resolve. Replace or remove the directive first. A
  node _inside_ included content can become an alias of an anchor in its own
  file.
- Deleting an anchored node, replacing a value with an anchor inside it, or
  renaming or clearing an anchor raises `ValueError` while an alias that the
  edit leaves in place still uses that anchor, and leaves the document as it
  was. An alias inside what the edit removes does not count: deleting
  `group: {base: &x 1, ref: *x}` as a whole is fine. The alias would have nothing
  left to point at, or, when the name is defined earlier too, it would quietly
  fall back to that earlier definition and read another value. The error names
  the alias and its line and column. Rewrite or `detach()` the alias first.
  Replacing the anchored value itself is fine, since the anchor stays on its
  position.

Set `anchor` to `None` to remove an anchor no alias uses. To break an existing
alias into an independent copy instead, use [`detach()`](#detaching-an-alias).

Renaming an anchor its aliases use is refused in one step, for the same
reason: the aliases would be left behind on the old name. Remove or rewrite
those aliases first (`detach()` each one in `aliases`, or delete them), then
rename the anchor, and use `make_alias(new_name)` to point nodes at the new
name again. `aliases` leaves out an alias inside a collection used as a mapping
key (`? [*x]`): reach it through [the key](#the-key-of-an-entry).

```python
import yamlrocks

doc = yamlrocks.loads(
    b"a: &x 1\nb: *x\nc: &x 2\nd: *x\n", option=yamlrocks.OPT_ROUND_TRIP
)

try:
    del doc["c"]  # `d` would fall back to the first `&x` and read 1
except ValueError as err:
    print(err)
# deleting this node would remove anchor '&x', still referenced by an alias '*x' at line 4, column 4; that alias would then read an earlier '&x' instead. Remove or rewrite the alias first.
```

## Emitting

There are two equivalent ways to render a `YAMLRocksDocument` back to YAML bytes. Both
return `bytes`, like every other emitter in YAMLRocks:

```python
import yamlrocks

doc = yamlrocks.loads(b"name: app\n", option=yamlrocks.OPT_ROUND_TRIP)

doc.to_yaml()  # b'name: app\n'
yamlrocks.dumps(doc)  # b'name: app\n'  (accepts a YAMLRocksDocument too)
```

Use `doc.to_yaml()` when you have a `YAMLRocksDocument` in hand; reach for
`yamlrocks.dumps(doc)` when a `YAMLRocksDocument` flows through code that already calls
`dumps` on whatever it is given.

## Saving to disk

A `YAMLRocksDocument` loaded from a file with [`load`](/guides/loading/) remembers where it
came from. Its `origin` attribute holds that path, and `save()` writes the
document back, returning the list of files it wrote:

<!-- verify: skip -->

```python
import yamlrocks

doc = yamlrocks.load("/config/app.yaml", option=yamlrocks.OPT_ROUND_TRIP)
doc["port"] = 9090

doc.origin  # '/config/app.yaml'
doc.save()  # ['/config/app.yaml']  - written in place
```

A document parsed with `loads` (from bytes, not a file) has `origin == None`. Give
it a destination with `set_origin`, or pass a path straight to `save`. The
following example is fully self-contained: it creates a real file in a temporary
directory, edits it, and saves it back.

```python
import os
import tempfile
import yamlrocks

work = tempfile.mkdtemp()
path = os.path.join(work, "app.yaml")
with open(path, "wb") as handle:
    handle.write(b"# service\nname: app\nport: 8080\n")

doc = yamlrocks.load(path, option=yamlrocks.OPT_ROUND_TRIP)
assert doc.origin == path

doc["port"] = 9090
written = doc.save()
assert written == [path]

# Only `port` changed; the comment and the rest are intact.
assert open(path, "rb").read() == b"# service\nname: app\nport: 9090\n"

# Redirect a document to a new path, then save a copy there.
other = os.path.join(work, "copy.yaml")
doc.set_origin(other)
doc.save()
assert os.path.exists(other)
```

You can also pass an explicit path to `save(path)` for a one-off write without
changing `origin`.

:::tip[Includes save too]
When a round-trip document was assembled from `!include` directives, `save()`
writes back only the included files you actually changed and leaves the rest
alone. See [includes](/guides/includes/) for the full story.
:::

## What is preserved (and one thing that normalizes)

Round-trip mode keeps the parts of a document that carry human intent:

- Head, inline, and trailing comments
- Inline-comment alignment (`x: 1      # note`) and `key:` / `-` to value
  padding (`example:    true`)
- The spaces and tabs between a key and its colon (`name    : value`), as in a
  file that lines its colons up
- The order of an anchor and a tag (`&a !t`) and the spaces around them
  (`key:  !t  value`)
- An anchor and a tag on lines of their own (`key: &name`, with `!config` on the
  line below), and a value on the line below them. They keep their lines when
  you rename the anchor, set another tag or replace the value. A copy writes
  them on one line. So does a comment you set behind the key of a mapping or
  list, and a comment between the anchor, the tag and the value can do the same.
- Single- and double-quoting, and literal (`|`) / folded (`>`) block scalars
- The escapes of a double-quoted text (`"\u00C4"`, `"\x41"`), as they are
  written
- A plain or quoted text written over more than one line, with its lines and their
  indentation: as a value, inside a flow collection (also as a key of a flow
  mapping), and behind a `?`. In a flow collection or behind a `?`, the lines move
  along when you copy it to another depth. A text goes on one line where YAML
  takes a key on one line only, and when you change it.
- Flow (`[a, b]`, `{a: 1}`) versus block collection layout
- The indentation of every block mapping and list, counted from the key or dash it
  belongs to, also in a file that mixes steps. A document that starts further in
  than the first column stays there.
- Tabs that part a value or a comment from what is in front of it on its line:
  behind the `:` or `-` (`key:<tab>value`), in front of a comment (`1<tab># note`),
  and behind the spaces a value below its key starts its line with. Each comes
  back in the exact mix of tabs and spaces it was written in, until you replace
  the value, set another comment, or copy it elsewhere: a rebuild writes spaces
  there.
- The blanks in front of a document that is a single value (`  [1, 2]`), until you
  replace that value.
- The column of a value on the line below its key or dash (`key:`, then the
  text further in), and of an anchor or tag on a line of its own above a block
  mapping or list
- A block mapping or list on the line of the `?` or `:` of an explicit key
  (`? long key`, then `: name: value`)
- An explicit key written without a `:` (`? key`), as in a `!!set`, with a comment
  behind it. It gets a `:` on the line below once you set a value, an anchor, a tag
  or a first comment on that entry. So does one that ends up right above an entry
  without a key (`: value`), which it would take as its own.
- An explicit `---` document-start marker, and which comments stand above it.
  Those belong to the document the `---` opens. A comment you set goes below
  the `---`.
- What stands behind a `---` on its line: a value (`--- text`, `--- |`), an
  anchor or tag (`--- !config`), or a comment (`--- # staging`), with the blanks in
  front of it and the blank lines below. Another value, anchor or tag goes there
  too. What has no place on that line goes below it: a block mapping or list, and
  a value with a comment line above it. So does an include directive.
- Empty documents in a stream (a bare `---`, or one holding only comments),
  comments included, so an edit never changes how many documents the stream
  holds. Indexing, `len()`, and `to_dict()` skip them and see only the
  documents with content.
- Everything around a value you replaced, a key or list item you added, an
  entry you deleted, or a comment or anchor you set: the new value, key, comment or
  anchor is written into a copy of the source, and the lines of a deleted entry
  are left out of it, so the rest of the file keeps its exact text and its line
  endings. A new `comment_before` takes the place of the comment lines right
  above, and keeps the blank lines around them. A new anchor goes in front of
  the value, or on the line of the key or dash of a block mapping or list. In
  a few places that
  does not fit, like a key added to or deleted from a flow mapping (`{a: 1}`), an
  item removed from a flow list that would take a comment of another item
  along, a new flow list item with a comment of its own, an item or key added
  right below a `|+` text, a comment behind a value in one or behind a value over more
  lines, or an
  anchor on a mapping that starts on its dash line (`- k: v`): those rebuild
  the document they are in. So does any other change, and any change in a file
  an `!include_dir_*` directory include reads. A file a plain `!include` reads
  takes your edit into its own text the same way. Rebuilding keeps all of the
  above, but normalizes
  the finer layout, like the line breaks inside a flow collection that holds
  comments.
- The documents of a stream you did not edit keep their source text: only the
  ones you changed are rebuilt. Deleting a document rebuilds the whole stream.
  So does a change that rebuilds a document in a stream that mixes line
  endings, or in one with a comment yamlrocks cannot place in a single
  document.
- Line endings: a rebuilt document writes the one its source uses throughout,
  `\n`, `\r\n` or a lone `\r`. A stream that mixes them is written in `\n`,
  except in text it keeps as written, like a block scalar or an empty
  document. A file ends the way it was loaded: without a line break, or with
  the blank lines it has at its end. Below block scalar text (`|` or `>`) the
  end is left as written, since a line there can be part of the value.
- Blank lines. A blank line between entries or comment lines, at
  the start of the file, or above or below a `---` or `...` keeps the spaces and
  tabs it holds. Right below a block scalar (`|` or `>`) a rebuild writes it
  empty, so it never becomes part of that text. The ones around a `---` stay
  with their document, and go when you delete it. A rebuild does not keep a
  blank line directly below a directive, or below an anchor or tag that has a
  line of its own above the document.
- The `...` that ends a document, with a comment behind it (`... # done`). A
  document below it that has no `---` does not get one. The `...` stays when you
  replace the root of its document, and goes when you delete the document. Of
  more than one `...` in a row, a rebuild keeps the first.
- One exception to the indentation: a mapping or list on the line of a `?`, or of
  the `:` below it (`: - a`), goes to a line of its own on a rebuild, two spaces in.
- Spaces and tabs at the end of a line. They stay behind a value that is
  replaced, and go with a value or comment that is removed.
- The space behind the `#` of a comment, or the lack of it: `#note`, `###` and
  `#!shebang` stay as they are. Both `#note` and `# note` read as `note`. A
  comment you set is written with the space.
- The column of a comment on a line of its own, counted from the entry it belongs
  to: a commented-out setting stays as deep as it was, and a `####` banner at the
  start of the line stays there. A comment you add or change lines up with its
  entry. So does one that a rebuild would otherwise write into the text of the
  block scalar (`|` or `>`) right above it. A comment line with a tab in front of it
  is not kept in its column, and neither is one inside a flow collection.
- Spaces and tabs in a flow collection: inside the brackets (`[ a ]`) and around
  every `,` and `:` (`[a,b]`, `{"a":1}`). They stay around a value that is
  replaced. A new entry gets the separator the others have between them, or `, `
  where those differ. A value that would run on into its key without a space gets
  one. A comma behind the last entry (`[a, b,]`) stays as well.
- The lines of a flow collection that is written over more than one, blank lines
  included. Their indentation counts from the key or dash the collection belongs
  to, so they move along with it. A flow collection that is a key without a `?` is
  joined onto one line, and so is what stands below a `?`, an anchor or a tag. One
  that holds comments gets a line per entry.
- A flow mapping key written without a `:` (`{a, b}`), which reads as a key
  without a value. A template placeholder like `{{ name }}` is one such mapping
  inside another, and stays as it is. A key gets its `:` once you give it a
  value.
- Anchors (`&name`), aliases (`*name`), and merge keys (`<<`)
- Custom tags and `!include` directives (see [includes](/guides/includes/)).
  A custom tag stays as written, so a round-trip load takes no `tags` or
  `tag_handler`: passing either raises `TypeError`.

Editing a value keeps all of that alignment intact: only the value itself
changes, and the spacing and comment on its line come along untouched.

```python
import yamlrocks

source = b"name: app   # three spaces before the hash\nport: 8080\n"
doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

# Untouched: byte-for-byte identical.
assert doc.to_yaml() == source

# Editing the value keeps the comment and its three-space gap; only "app" moves.
doc["name"] = "web"
doc.to_yaml()
# b'name: web   # three spaces before the hash\nport: 8080\n'
```

There is one honest exception, and it applies only to a comment you write
yourself: a comment **set** through the [`comment`](#yamlrocksnode) API uses a
single space before the `#` and one behind it, because a freshly written comment
has no original spacing to keep.

## Upgrading 1.1 spellings in place

Because round-trip mode is byte-preserving, a document written with YAML 1.1
spellings (`yes`/`no`, `0777`) is dumped back out exactly as written: the
legacy forms survive. To accept that input but emit canonical 1.2 while keeping
comments and layout, add `OPT_UPGRADE_1_1`:

```python
import yamlrocks

source = b"# device settings\nenabled: yes # was on\nmask: 0777\n"

doc = yamlrocks.loads(
    source, option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_UPGRADE_1_1
)
doc.to_yaml()
# b'%YAML 1.2\n---\n# device settings\nenabled: true # was on\nmask: 511\n'
```

The re-emitted document is stamped with a `%YAML 1.2` directive so it declares
itself upgraded and is read back as 1.2, not re-coerced. Only the rewritten
scalars and the stamp are new: they are written into the source like an edit,
so the rest of the file keeps its exact text, and so do the edits you make
after. A rewrite that changes a tag, or quotes a key past the length a key may
have, rebuilds its document instead (see
[the upgrade guide](/guides/yaml-11-vs-12/#the-upgrade-path)). This is the
gentle way to ease a configuration off the old schema without a reformat.
`OPT_UPGRADE_1_1` needs `OPT_ROUND_TRIP`: alone it raises, and for a plain 1.1
read of Python values `OPT_YAML_1_1` is the flag.

With `OPT_INCLUDES`, the content an `!include` brings into the tree follows the
document that includes it: it is read, and so upgraded, under the schema that
document reads with. That is its `%YAML` directive, or the load options without
one, and always 1.1 under `OPT_PYYAML_COMPAT`. The included file's own `%YAML`
directive is not honored for that content yet. Later documents of an included
file are not part of the tree; they are upgraded under their own `%YAML`
directive, or under the load options when they have none. `save()` rewrites a
`%YAML 1.1` an included file declares to `%YAML 1.2` only for content that was
upgraded, so under a document that reads as 1.2 the file's first document is
left as is. A file that declares no version stays without one. See
[easing into YAML 1.2](/guides/yaml-11-vs-12/#easing-into-yaml-12).

## See also

- [Loading YAML](/guides/loading/): plain parsing without the editing layer.
- [Includes](/guides/includes/): edit and save values that live in `!include`d files.
- [Annotated mode](/guides/annotated/): read-only line and column for every node.
- [YAML 1.1 vs 1.2](/guides/yaml-11-vs-12/): the `OPT_UPGRADE_1_1` bridge mode.
- [Dumping YAML](/guides/dumping/): emit plain Python objects.
- [API reference](/reference/api/) and [options](/reference/options/).
