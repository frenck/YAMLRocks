---
title: Options
description: Every OPT_* flag, grouped by what it affects, with runnable examples.
---

Options are integer bit flags. Combine them with
the bitwise-OR operator `|` and pass the result as `option`:

```python
import yamlrocks

yamlrocks.dumps(
    {"b": 1, "a": 2}, option=yamlrocks.OPT_SORT_KEYS | yamlrocks.OPT_INDENT_4
)
# b'a: 2\nb: 1\n'
```

## Where each flag applies

A flag belongs to the functions it does something on. Pass it anywhere else and
the call raises [`YAMLRocksOptionError`](/reference/exceptions/#option-errors),
naming the functions the flag does apply to. Build the mask for the call you are
making: a mask that mixes load flags and dump flags raises on both.

| Flags                                                                                                                                                                                                                        | `loads` | `loads_all` | `dumps` | `to_json` |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :-----: | :---------: | :-----: | :-------: |
| `OPT_YAML_1_1`, `OPT_PYYAML_COMPAT`, `OPT_SINGLE_QUOTES`, `OPT_NULL_AS_KEYWORD`, `OPT_NULL_AS_TILDE`                                                                                                                         |   yes   |     yes     |   yes   |           |
| `OPT_UPGRADE_1_1`, `OPT_YAML_1_1_WARN`, `OPT_ROUND_TRIP`, `OPT_ANNOTATED`, `OPT_ANNOTATE_NUMBERS`, `OPT_PASSTHROUGH_TAG`, `OPT_DUPLICATE_KEYS_ERROR`, `OPT_DUPLICATE_KEYS_WARN`, `OPT_REJECT_COMPLEX_KEYS`, `OPT_TIMESTAMPS` |   yes   |     yes     |         |           |
| `OPT_INCLUDES`, `OPT_INCLUDE_DIR_RECURSIVE`, `OPT_SECRETS`, `OPT_ENV_VAR`, `OPT_SECRET_NOT_FOUND_WARN`, `OPT_ENV_VAR_NOT_FOUND_WARN`                                                                                         |   yes   |             |         |           |
| `OPT_INDENT_2`, `OPT_INDENT_4`, `OPT_SORT_KEYS`, `OPT_SERIALIZE_NUMPY`, `OPT_PASSTHROUGH_DATETIME`, `OPT_PASSTHROUGH_DATACLASS`, `OPT_OMIT_MICROSECONDS`, `OPT_NAIVE_UTC`, `OPT_UTC_Z`                                       |         |             |   yes   |    yes    |
| `OPT_INDENTLESS_SEQUENCES`, `OPT_FLOW_STYLE`, `OPT_EXPLICIT_START`, `OPT_EXPLICIT_END`                                                                                                                                       |         |             |   yes   |           |

The file functions follow their counterparts: `load` takes what `loads` takes,
`load_all` what `loads_all` takes, and `dump` what `dumps` takes. The include,
secret and env var flags are `loads` only, because `loads_all` resolves no
includes.

<!-- verify: raises YAMLRocksOptionError -->

```python
import yamlrocks

yamlrocks.loads(b"b: 1\na: 2\n", option=yamlrocks.OPT_SORT_KEYS)
# yamlrocks.YAMLRocksOptionError: loads() does not take OPT_SORT_KEYS: it only applies to dumps() and to_json()
```

## Combining flags

Among the flags a function takes, four rules decide which combinations make
sense. A combination that breaks one raises `YAMLRocksOptionError`, and the
message names every flag that broke it:

- **Pick one of a pair.** `OPT_INDENT_2` and `OPT_INDENT_4`, `OPT_ROUND_TRIP` and
  `OPT_ANNOTATED`, `OPT_DUPLICATE_KEYS_ERROR` and `OPT_DUPLICATE_KEYS_WARN`,
  `OPT_NULL_AS_KEYWORD` and `OPT_NULL_AS_TILDE`, `OPT_YAML_1_1` and
  `OPT_PYYAML_COMPAT` (PyYAML's schema already is a variant of YAML 1.1),
  `OPT_INDENTLESS_SEQUENCES` and `OPT_FLOW_STYLE` (flow style writes no block
  sequences, unless a `represent` callback is given: that can ask for one), and
  `OPT_PASSTHROUGH_DATETIME` with any of `OPT_OMIT_MICROSECONDS`,
  `OPT_NAIVE_UTC` and `OPT_UTC_Z` (the `default` hook formats dates and times
  then). Each pair contradicts itself, so neither flag wins: the call raises.
- **A modifier needs its flag.** `OPT_ANNOTATE_NUMBERS` needs `OPT_ANNOTATED`,
  `OPT_INCLUDE_DIR_RECURSIVE` needs `OPT_INCLUDES`, `OPT_SECRET_NOT_FOUND_WARN`
  needs `OPT_SECRETS`, `OPT_ENV_VAR_NOT_FOUND_WARN` needs `OPT_ENV_VAR`, and
  `OPT_UPGRADE_1_1` needs `OPT_ROUND_TRIP`: upgrading rewrites a round-trip
  document, and plain values have nothing to rewrite. For a plain 1.1 read, use
  `OPT_YAML_1_1`.
- **Write styles on a load need round trip.** On a load, `OPT_SINGLE_QUOTES`,
  `OPT_NULL_AS_KEYWORD` and `OPT_NULL_AS_TILDE` set how a round-trip document
  writes what you edit, so a load takes them only with `OPT_ROUND_TRIP`.
- **Python value flags do not go with round trip.** `OPT_PASSTHROUGH_TAG` and
  `OPT_REJECT_COMPLEX_KEYS` shape the Python values a load builds. A round-trip
  document keeps tags and keys as written, so next to `OPT_ROUND_TRIP` they
  raise.

`OPT_INDENT_2` names the default indent of `dumps`, and is accepted for exactly
that. Two pairs stay allowed though one flag shapes what the other does.
`OPT_FLOW_STYLE` with `OPT_INDENT_4` writes the same flow output as flow style
alone, until a line wraps: the indent then sets how far the continuation lines
are indented. `OPT_FLOW_STYLE` with `OPT_NULL_AS_KEYWORD` names what flow style
writes anyway, a `null`. A round-trip document passed to `dumps` takes no flag
at all: it writes its own layout (see [`dumps`](/reference/api/#dumps)).

<!-- verify: raises YAMLRocksOptionError -->

```python
import yamlrocks

yamlrocks.loads(b"a: 1\n", option=yamlrocks.OPT_ROUND_TRIP | yamlrocks.OPT_ANNOTATED)
# yamlrocks.YAMLRocksOptionError: OPT_ROUND_TRIP and OPT_ANNOTATED cannot be combined: a load returns a round-trip document or annotated values, not both
```

## Values that are not flags

An `option` value has to be a combination of `OPT_*` flags. One with a bit no
flag uses (a typo, or a flag from a newer version), or one that is negative or
does not fit in 64 bits, raises
[`YAMLRocksOptionError`](/reference/exceptions/#option-errors), a `ValueError`
whose message names the unknown bits in hex. A `bool` raises `TypeError`:
`True` is the integer 1, and would otherwise quietly mean `OPT_YAML_1_1`. An
`IntFlag` or `IntEnum` member is fine, it is an int.

## Arguments that need a flag

Some keyword arguments of `loads` serve a flag, and do nothing without it. Pass
one without its flag and the call raises `TypeError`, as it would for an
argument the function does not take at all. The message names every such
argument:

- `include_dir` needs `OPT_INCLUDES` or `OPT_SECRETS`: it is where `!include`
  paths and `secrets.yaml` are looked up.
- `on_missing_secret` needs `OPT_SECRETS`, and `on_missing_env_var` needs
  `OPT_ENV_VAR`.
- `tags` and `tag_handler` do not go with `OPT_ROUND_TRIP`, on `loads` and
  `loads_all` alike: a round-trip document keeps tags as written.

An argument counts as given when it is anything but `None`, so an empty
`tags={}` counts too.

<!-- verify: raises TypeError -->

```python
import yamlrocks

yamlrocks.loads(b"a: 1\n", include_dir="config")
# TypeError: loads() does not take include_dir without OPT_INCLUDES or OPT_SECRETS
```

It works the other way around too: `OPT_INCLUDES` and `OPT_SECRETS` need
`include_dir`. It is the directory they resolve against and the boundary of what they
read, so `loads` does not guess it, and does not fall back to the
current working directory. `load()` with a file path passes the file's own
directory for you; `load()` on an open file object has no directory, so it needs
`include_dir` as `loads` does. `OPT_ENV_VAR` reads no file and needs none.

<!-- verify: raises TypeError -->

```python
import yamlrocks

yamlrocks.loads(b"a: 1\n", option=yamlrocks.OPT_SECRETS)
# TypeError: loads() needs include_dir with OPT_SECRETS: pass the directory to resolve against (nothing outside it is read); load() with a file path uses the file's own directory
```

Every check on this page runs before the input is read, on every function that
takes `option`: first the value itself, then where each flag applies, then the
combining rules, then the arguments, in that order.

## Parsing

These flags change how `loads`, `loads_all`, `load`, and `load_all` interpret a
document. The include, secret and env var flags are for `loads` and `load`
only.

| Flag                         | Effect                                                                                                                                                                                                                                                                                                                                                                               |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `OPT_YAML_1_1`               | Use the YAML 1.1 schema: `yes`/`no`/`on`/`off` booleans (and bare `y`/`n`, per the spec), `0777` octals, and sexagesimal numbers. On `dumps`, also quotes the strings only 1.1 reads as non-strings (bare `y`/`n`, sexagesimal) so the output re-reads identically under 1.1.                                                                                                        |
| `OPT_PYYAML_COMPAT`          | Use PyYAML's deliberately off-spec boolean set: `yes`/`no`/`on`/`off`/`true`/`false` but **not** bare `y`/`n` (they stay strings). Implies the 1.1 schema and timestamp resolution (`OPT_TIMESTAMPS`); matches the PyYAML ecosystem. Like `safe_load`, `loads` rejects a multi-document stream (`OPT_ROUND_TRIP` keeps them all). Also accepts unindented flow content, like PyYAML. |
| `OPT_TIMESTAMPS`             | Resolve a plain, untagged scalar matching a timestamp shape (`2024-01-15`, `2024-01-15T13:30:45Z`) to a Python `date`/`datetime`, the way PyYAML does. Off by default (YAML 1.2 core has no timestamp type). A quoted `"2024-01-15"` stays a string. Applies on every load, round-trip and annotated mode included.                                                                  |
| `OPT_ROUND_TRIP`             | Return a [`YAMLRocksDocument`](/reference/api/#yamlrocksdocument) preserving comments, anchors, and formatting.                                                                                                                                                                                                                                                                      |
| `OPT_ANNOTATED`              | Return [`dict`/`list`/`str` subclasses](/reference/api/#yamlrocksannotateddict-yamlrocksannotatedlist-yamlrocksannotatedstr) carrying source line and column.                                                                                                                                                                                                                        |
| `OPT_ANNOTATE_NUMBERS`       | With `OPT_ANNOTATED`, also annotate `int`/`float` (as `YAMLRocksAnnotatedInt`/`Float`) so numbers carry a source location. Off by default; makes `type(x) is int` false. `bool`/`None` stay plain.                                                                                                                                                                                   |
| `OPT_REJECT_COMPLEX_KEYS`    | Reject a collection (sequence or mapping) used as a mapping key, raising [`YAMLRocksComplexKeyError`](/reference/exceptions/) with a location, instead of converting it to a `tuple` (a mapping key becomes a `tuple` of its pairs). Off by default (accept-and-convert is spec-compliant). For scalar-keyed consumers; catches the unquoted-template typo early.                    |
| `OPT_INCLUDES`               | Resolve the `!include` family of tags. Needs `include_dir`, or use `load()` with a path so includes resolve next to the file; without either it raises `TypeError`. `include_dir` without this flag or `OPT_SECRETS` raises `TypeError` too.                                                                                                                                         |
| `OPT_INCLUDE_DIR_RECURSIVE`  | Make the `!include_dir_*` tags descend into subdirectories (`os.walk`-style); off by default (top level only).                                                                                                                                                                                                                                                                       |
| `OPT_SECRETS`                | Resolve `!secret name` against a `secrets.yaml`, searching up to the config root (`include_dir`). Needs `include_dir`, or use `load()` with a path; without either it raises `TypeError`.                                                                                                                                                                                            |
| `OPT_SECRET_NOT_FOUND_WARN`  | Downgrade an undefined `!secret` from a hard error to a logged WARNING that resolves to `None`, so one pass reports every miss. Off by default (loading stays fail-fast). For a structured per-miss callback, see [`on_missing_secret`](/reference/api/#loads), which needs `OPT_SECRETS` too.                                                                                       |
| `OPT_ENV_VAR`                | Resolve `!env_var NAME [default]` against the process environment.                                                                                                                                                                                                                                                                                                                   |
| `OPT_ENV_VAR_NOT_FOUND_WARN` | Downgrade a bare undefined `!env_var` (no default) from a hard error to a logged WARNING that resolves to `None`, so one pass reports every miss. Off by default. For a structured per-miss callback, see [`on_missing_env_var`](/reference/api/#loads), which needs `OPT_ENV_VAR` too.                                                                                              |
| `OPT_UPGRADE_1_1`            | With `OPT_ROUND_TRIP`, read as YAML 1.1 and rewrite the document as canonical 1.2, a bridge for [easing into 1.2](/guides/yaml-11-vs-12/#easing-into-yaml-12). Needs `OPT_ROUND_TRIP`; for a plain 1.1 read, use `OPT_YAML_1_1`.                                                                                                                                                     |
| `OPT_YAML_1_1_WARN`          | Log (on the `yamlrocks` logger) each scalar that resolves to a different type under 1.1 than 1.2, a migration aid. Covers each document read as 1.1: by `OPT_YAML_1_1` or `OPT_UPGRADE_1_1`, or by its own `%YAML 1.1`.                                                                                                                                                              |
| `OPT_PASSTHROUGH_TAG`        | Surface custom-tagged values as [`YAMLRocksTag`](/reference/api/#yamlrockstag) objects instead of dropping the tag.                                                                                                                                                                                                                                                                  |
| `OPT_DUPLICATE_KEYS_ERROR`   | Raise `YAMLRocksDecodeError` on a repeated mapping key (default: last wins). The merge key `<<` is exempt.                                                                                                                                                                                                                                                                           |
| `OPT_DUPLICATE_KEYS_WARN`    | Log a repeated mapping key on the `yamlrocks` logger (`WARNING`) but keep the last value.                                                                                                                                                                                                                                                                                            |

By default `yes` is a plain string in YAML 1.2; `OPT_YAML_1_1` switches to the
older schema where it is a boolean:

```python
import yamlrocks

yamlrocks.loads(b"a: yes")  # {'a': 'yes'}
yamlrocks.loads(b"a: yes", option=yamlrocks.OPT_YAML_1_1)  # {'a': True}
```

The same flag makes `dumps` produce 1.1-safe output: a string only YAML 1.1 reads
as a non-string (a bare `y`/`n`, or sexagesimal like `10:20:30`) is quoted, so it
survives a round-trip through a 1.1 reader:

```python
import yamlrocks

yamlrocks.dumps({"elapsed": "10:20:30"})  # b'elapsed: 10:20:30\n'
yamlrocks.dumps(
    {"elapsed": "10:20:30"}, option=yamlrocks.OPT_YAML_1_1
)  # b'elapsed: "10:20:30"\n'
```

Both `OPT_YAML_1_1` and `OPT_PYYAML_COMPAT` also quote a string that is just `=`.
YAMLRocks reads a bare `=` as a string, but PyYAML refuses to load a document that
has one as a value.

Inside `[]` and `{}`, both also quote a string with a `?` in it, such as
`["http://x/?a=1"]`. PyYAML's default loader refuses a bare one there.

With both, a Python `date` or `datetime` is written plain, and a string that looks
like one is quoted. PyYAML then reads the first as a date, and the second as a
string:

```python
import datetime
import yamlrocks

yamlrocks.dumps(
    {"day": datetime.date(2024, 1, 15), "text": "2024-01-15"},
    option=yamlrocks.OPT_PYYAML_COMPAT,
)  # b'day: 2024-01-15\ntext: "2024-01-15"\n'
```

### Timestamps

YAML 1.2's core schema has no timestamp type, so a date or datetime scalar is a
plain string by default. `OPT_TIMESTAMPS` opts into PyYAML-style resolution: a
plain, untagged scalar matching a timestamp shape becomes a `datetime.date` or
`datetime.datetime`. `OPT_PYYAML_COMPAT` implies it.

```python
import datetime
import yamlrocks

yamlrocks.loads(b"day: 2024-01-15")  # {'day': '2024-01-15'}
yamlrocks.loads(
    b"day: 2024-01-15", option=yamlrocks.OPT_TIMESTAMPS
)  # {'day': datetime.date(2024, 1, 15)}
```

Only plain scalars resolve: a quoted `"2024-01-15"` is explicitly a string and
stays one, matching PyYAML. `Z` and an explicit offset produce timezone-aware
datetimes; a value with no zone is naive. A timestamp-shaped but out-of-range
value (`2024-13-01`) falls back to a string rather than raising.

Unlike the full 1.1 schema, `OPT_TIMESTAMPS` on its own keeps everything else 1.2
clean, so `NO` stays `"NO"` and `0777` stays `"0777"`; you get typed dates without
the other 1.1 footguns. It applies on every load, also in files that `!include`
brings in and to the values of a `secrets.yaml`. An `!env_var` value is always a
string. In round-trip mode `to_dict()`, indexing, `walk()`, and `keys()` on a
`YAMLRocksDocument` all resolve timestamps too (the source still re-emits
byte-for-byte), and you can
[assign a date](/guides/round-trip/#assigning-a-date). In
[annotated mode](/guides/annotated/) a timestamp is a plain `date`/`datetime`,
which carries no source location.

`OPT_DUPLICATE_KEYS_ERROR` rejects a repeated key with the offending location in
the message:

<!-- verify: raises YAMLRocksDecodeError -->

```python
import yamlrocks

source = """
a: 1
a: 2
"""

yamlrocks.loads(source, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)
# yamlrocks.YAMLRocksDecodeError: duplicate mapping key: a at line 2, column 1
```

A string key is named as written. Any other key is shown as compact YAML, the
way you would write it in a flow collection: `1.0`, `true`, `null`, `[a, 1.0]`,
`{b: c}`, or `!tag value`. A very long or deeply nested key is cut off after 100
characters, ending in `...`.

An alias is the node its anchor names, so an alias key repeats the key that
anchor is on: `&k [a]: 1` followed by `*k : 2` is a duplicate, named `[a]`. The
alias refers to the nearest `&k` before it, so a redefined anchor counts as its
latest definition.

Keys compare as they do in the `dict` you get back. A collection key becomes a
tuple there, and a mapping becomes a tuple of its pairs, so `{a: 1}` and
`[[a, 1]]` are the same key, and so are `{}` and `[]`.

For a non-fatal middle ground, `OPT_DUPLICATE_KEYS_WARN` keeps the last value but
logs each duplicate on the `yamlrocks` logger, so you can surface them through
your existing logging configuration without catching an exception:

```python
import logging
import yamlrocks

source = """
a: 1
a: 2
"""

logging.getLogger("yamlrocks")  # configure/route as you like
yamlrocks.loads(source, option=yamlrocks.OPT_DUPLICATE_KEYS_WARN)
# logs WARNING "duplicate mapping key 'a' ...", returns {'a': 2}
```

The message says where the repeated key is. When you load from a path, it names
the file too: `in "/config/lights.yaml", line 3, column 1`. For a key in an
included file, that is the included file.

When moving a YAML 1.1 codebase to 1.2, `OPT_YAML_1_1_WARN` (alongside
`OPT_YAML_1_1` or `OPT_UPGRADE_1_1`) logs every scalar that the two schemas type
differently, so you can find each `yes`/`no` boolean, `0777` octal, or
sexagesimal that would silently become a plain string under 1.2. In a
multi-document stream it covers each document read as 1.1, and a document that
declares `%YAML 1.2` has nothing to report, unless `OPT_PYYAML_COMPAT` is set,
which reads every document as 1.1 whatever its directive says:

```python
import yamlrocks

source = """
enabled: yes
mask: 0777
"""

yamlrocks.loads(
    source,
    option=yamlrocks.OPT_YAML_1_1 | yamlrocks.OPT_YAML_1_1_WARN,
)
# logs "YAML 1.1 syntax 'yes' resolves as bool in 1.1 but str in 1.2 ..." (and 0777)
```

## Emitting

These flags change how `dumps` and `dump` format output. Indentation defaults to
two spaces. `to_json` takes the indent flags and `OPT_SORT_KEYS` as well, and a
round-trip load takes `OPT_SINGLE_QUOTES` and the null flags to style later
edits.

| Flag                       | Effect                                                                                                                                                |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| `OPT_INDENT_2`             | Two-space indentation (the default).                                                                                                                  |
| `OPT_INDENT_4`             | Four-space indentation.                                                                                                                               |
| `OPT_SORT_KEYS`            | Sort mapping keys alphabetically.                                                                                                                     |
| `OPT_FLOW_STYLE`           | Emit flow style (`{}` / `[]`) instead of block style.                                                                                                 |
| `OPT_SINGLE_QUOTES`        | Use single quotes when quoting, instead of the default double.                                                                                        |
| `OPT_INDENTLESS_SEQUENCES` | Align a sequence's dashes with its key instead of indenting. Not with `OPT_FLOW_STYLE`, which writes no block sequences, unless `represent` is given. |
| `OPT_EXPLICIT_START`       | Emit a `---` document-start marker.                                                                                                                   |
| `OPT_EXPLICIT_END`         | Emit a `...` document-end marker.                                                                                                                     |
| `OPT_NULL_AS_KEYWORD`      | Emit `None` as the explicit `null` keyword instead of blank.                                                                                          |
| `OPT_NULL_AS_TILDE`        | Emit `None` as the `~` indicator instead of blank.                                                                                                    |

```python
import yamlrocks

yamlrocks.dumps({"a": [1, 2]}, option=yamlrocks.OPT_FLOW_STYLE)
# b'{a: [1, 2]}\n'

yamlrocks.dumps(
    {"a": 1}, option=yamlrocks.OPT_EXPLICIT_START | yamlrocks.OPT_EXPLICIT_END
)
# b'---\na: 1\n...\n'
```

### Null style

When `dumps` serializes `None`, it leaves the value **blank** by default
(`key:`), matching the dominant real-world configuration style.
`OPT_NULL_AS_KEYWORD` switches to the explicit `null` keyword and
`OPT_NULL_AS_TILDE` to `~`; set one of them, not both. All three forms parse
back to `None`, so the choice is purely cosmetic.

The blank form is used only where it reads back unambiguously as null: a block
mapping value (`key:`) or a block sequence entry (`-`). At the top level, inside a
flow collection, or as a mapping key it falls back to `null`, so the output is
always valid YAML 1.2. The `~` form is unambiguous everywhere and is used as-is.

```python
import yamlrocks

yamlrocks.dumps({"a": None})
# b'a:\n'

yamlrocks.dumps({"a": None}, option=yamlrocks.OPT_NULL_AS_KEYWORD)
# b'a: null\n'

yamlrocks.dumps({"a": None}, option=yamlrocks.OPT_NULL_AS_TILDE)
# b'a: ~\n'
```

:::note[Round-trip editing]
The same default applies when you edit a round-trip
[`YAMLRocksDocument`](/reference/api/#yamlrocksdocument) and assign `None` to a key: it re-emits as
a blank value (`key:`). `OPT_NULL_AS_KEYWORD` or `OPT_NULL_AS_TILDE` at load time
switches assigned nulls to `null` or `~`. A null that was already in the file
keeps its original form, so an untouched value always re-emits byte-for-byte.

```python
import yamlrocks

doc = yamlrocks.loads(b"x: 1\n", option=yamlrocks.OPT_ROUND_TRIP)
doc["x"] = None
doc.to_yaml()
# b'x:\n'
```

:::

## Type serialization

These flags control how `dumps` and `to_json` render standard-library values.

| Flag                        | Effect                                                                                                                                   |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `OPT_SERIALIZE_NUMPY`       | Serialize numpy arrays and scalars (off by default; without it they raise `YAMLRocksEncodeError`).                                       |
| `OPT_OMIT_MICROSECONDS`     | Drop the microsecond field from `datetime` and `time`.                                                                                   |
| `OPT_NAIVE_UTC`             | Treat a naive `datetime` as UTC, appending a `+00:00` offset.                                                                            |
| `OPT_UTC_Z`                 | Render a `+00:00` UTC offset as `Z`.                                                                                                     |
| `OPT_PASSTHROUGH_DATETIME`  | Do not auto-serialize `datetime`/`date`/`time`; route them to `default`. Not with the three flags above, as `default` formats them then. |
| `OPT_PASSTHROUGH_DATACLASS` | Do not auto-serialize dataclass instances; route them to `default`.                                                                      |

The datetime flags compose. A UTC datetime renders in full ISO 8601 by default;
combine `OPT_OMIT_MICROSECONDS` and `OPT_UTC_Z` for the compact form:

```python
import datetime
import yamlrocks

dt = datetime.datetime(2026, 6, 5, 12, 30, 45, 123456, tzinfo=datetime.timezone.utc)

yamlrocks.dumps(dt)
# b'2026-06-05T12:30:45.123456+00:00\n'

yamlrocks.dumps(dt, option=yamlrocks.OPT_OMIT_MICROSECONDS | yamlrocks.OPT_UTC_Z)
# b'2026-06-05T12:30:45Z\n'
```

The passthrough flags hand a value to your `default` callback instead of using
the built-in renderer, so you can emit a custom format:

```python
import datetime
import yamlrocks


def default(obj):
    if isinstance(obj, datetime.datetime):
        return obj.strftime("%Y/%m/%d")
    raise TypeError


yamlrocks.dumps(
    {"when": datetime.datetime(2026, 6, 5)},
    default=default,
    option=yamlrocks.OPT_PASSTHROUGH_DATETIME,
)
# b'when: 2026/06/05\n'
```

## See also

- [API reference](/reference/api/): the functions these flags configure.
- [Dumping](/guides/dumping/): emit styles and the `default` hook.
- [YAML 1.1 vs 1.2](/guides/yaml-11-vs-12/): what `OPT_YAML_1_1` changes.
