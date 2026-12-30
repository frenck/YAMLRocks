---
title: Architecture
description: How YAMLRocks is built, from raw bytes through the scanner and parser to Python objects.
---

YAMLRocks is a Rust extension (via PyO3, built by maturin) with a thin Python
package on top. It ships its own YAML scanner and parser rather than depending on
an external one, which is what makes first-class comments, native includes, and
source tracking possible. This page is a code map: it follows a document through
the pipeline and points at where each stage lives in `src/`.

## The pipeline

```text
bytes -> scanner -> tokens -> parser -> events ┬-> decoder  -> Value tree   -> Python objects    (fast path)
                                               └-> composer -> YamlNode AST -> YAMLRocksDocument (round-trip)
```

The split after `events` is the central design choice: one front end (scanner
and parser) feeds two back ends. The fast path is tuned for throughput; the
round-trip path keeps what it takes to write a document back as it was typed.
The resolver, which turns the text of a plain scalar into a type, serves both:
the decoder calls it as it builds the `Value` tree, and the round-trip side
calls it when its tree is read as data.

Which back end runs is decided by the option flags on the call. `OPT_ROUND_TRIP`
returns a `YAMLRocksDocument`. `OPT_ANNOTATED` and the include, secret, and
env-var flags go through the composer too, since they need source positions,
but hand back data. Everything else takes the fast path.

## A worked example

Two lines, followed through every stage. Each output names the helper that
prints it, so this doubles as a recipe for looking at your own input.

```yaml
a: 1 # c
b: [2, 3]
```

### Tokens

```text
StreamStart 0:0@0
BlockMappingStart 0:0@0
Key 0:0@0
Scalar plain "a" 0:0@0..1
Value 0:1@1
Scalar plain "1" 0:3@3..4
Key 1:0@9
Scalar plain "b" 1:0@9..10
Value 1:1@10
FlowSequenceStart 1:3@12
Scalar plain "2" 1:4@13..14
FlowEntry 1:5@14
Scalar plain "3" 1:7@16..17
FlowSequenceEnd 1:8@17
BlockEnd 2:0@19
StreamEnd 2:0@19
```

Each line is a kind, where it starts as `line:column@offset` (zero-based), and
`..end` when it has a width. A `Key` stands in front of `a`, although the
scanner only learns `a` is a key at the `:`. The comment is not a token: with
recording on, the scanner keeps it apart, as `0:5@5 "c"`. The numbers are still
text. `render_stream` and `render_comments` in `src/scanner/token_tests.rs`
print these lines; `assert_tokens` and `assert_comments` pin them in a test.

### Events

```text
+STR
+DOC
+MAP
=VAL :a
=VAL :1
=VAL :b
+SEQ []
=VAL :2
=VAL :3
-SEQ
-MAP
-DOC
-STR
```

This is the YAML test suite's `test.event` format: `+` opens, `-` closes,
`=VAL :` is a plain scalar, `[]` marks flow. The flow sequence is a start and
end pair around its items, and in the mapping a key and a value alternate.
An anchor or tag would follow the event it sits on (`=VAL &x <tag> :a`).
Positions and indicators ride on the events too; this format leaves them out. `read_events(input, ParseOptions::default())` in
`src/parser/test_event.rs` writes these lines and checks the stream is
well-formed. The Rust tests hold every valid YAML test suite case to its
`test.event` this way, and the `events` fuzz target runs the same check.

### Fast path

The decoder pulls those events and types each plain scalar as it builds the
tree. Its `Debug` form:

```text
Mapping([(String("a"), Int(1)), (String("b"), Sequence([Int(2), Int(3)]))])
```

This is the step where `1` becomes an `Int`, under the YAML 1.2 core schema by
default. The comment is gone: the decoder never asked for it. The `decode`
helper in `src/decode/decoder/tests.rs` returns this tree, and `outcome` writes
it in a compact notation (`{"a": 1, "b": [2, 3]}`).

### Round-trip path

The composer pulls the same events, with comment recording on, and builds a
`YamlNode` tree. The `layout` helper in the tests of `src/roundtrip/composer.rs`
writes it out, one node per line, followed by what the emitter writes from it:

```text
map 0:0@0..1:9@18 Block | start false directives [] bom false None
  "a" Plain 0:0@0..0:1@1
  "1" Plain 0:3@3..0:4@4 Comments { blank_before: 0, head: [], inline: Some("c"), inline_spaces: 1, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false }
  "b" Plain 1:0@9..1:1@10
  seq 1:3@12..1:9@18 Flow Comments { blank_before: 0, head: [], inline: None, inline_spaces: 0, inline_before_value: false, value_pad: 1, compact: false, raw: None, foot: [], modified: false }
    "2" Plain 1:4@13..1:5@14
    "3" Plain 1:7@16..1:8@17
emits "a: 1 # c\nb: [2, 3]\n"
```

A block mapping holds two keys, a scalar, and a flow sequence of two scalars.
The scalars are still text with their style (`"1" Plain`): they are typed only
when the tree is read as data. The comment post-pass made `# c` the inline
comment of the value `1`, and kept the one space in front of the `#` in
`inline_spaces`. Both live in the node's extras and are read through
`YamlNode::comments()` (`src/roundtrip/ast.rs`).

The last line is the emitter rebuilding the document from the tree alone, and
here it matches the source byte for byte. From Python the document is reached
like this (`emit_from_tree` in `tests/reemit.py` gives the rebuild):

```python
import yamlrocks

text = "a: 1 # c\nb: [2, 3]\n"
yamlrocks.loads(text)  # {'a': 1, 'b': [2, 3]}
doc = yamlrocks.loads(text, option=yamlrocks.OPT_ROUND_TRIP)
doc.to_yaml() == text.encode()  # True
doc.node["a"].comment  # 'c'
doc["b"][1] = 4
doc.to_yaml()  # b'a: 1 # c\nb: [2, 4]\n'
```

## Front end

### Scanner (`src/scanner/`)

A state machine over a UTF-8 reader (`reader.rs`) that tracks indentation and
block/flow context and recognizes every scalar style: plain, single- and
double-quoted, literal (`|`), and folded (`>`). Scalars are scanned in
`scalar.rs` and tokens are defined in `token.rs`. Comments are recorded with
their spans (`comment.rs`) only when the reader asks: the composer does, the
fast decoder does not, so there a comment is skipped without copying its text.

The scanner does not know the schema, with one exception: `OPT_PYYAML_COMPAT`
turns on `lenient_flow_indent` (through `ParseOptions::for_schema` in
`src/parser/mod.rs`), which accepts flow content at or below its block's
indentation, as PyYAML does.

### Parser (`src/parser/`)

A state machine over the scanner (`mod.rs`) that hands out one event at a
time: stream, document, mapping and sequence start and end, scalar, and alias.
Each event carries its span and end offset, its anchor and tag, and the
indicators the round-trip path needs (the `?` of an explicit key, the `-` of a
block sequence entry). The parser owns the grammar. Every collection it opens it
closes, keys and values alternate, and an empty node is an empty plain scalar,
so both back ends read the same well-formed events and neither checks the
grammar again
([ADR-022](https://github.com/frenck/yamlrocks/blob/main/adr/022-one-pull-parser-for-every-reader.md)).
One marker event, `RetroactivePair`, covers the single shape the scanner does
not mark as a key: a flow collection used as a key in a flow sequence
(`[[a]: b]`). The parser never recurses per nesting level: the states to return
to live on an explicit stack.

The parser checks the stream-level rules as it reaches each construct: the
shape of a `%YAML` directive, at most one `%YAML` and one `%TAG` per handle, a
`---` after every directive run, no content after a complete document without a
marker, tag handles in scope for their own document only (`tags.rs`), one anchor
per node, no properties on an alias, and the nesting depth cap. Their messages
live in `rules.rs`. A document that breaks one is rejected once, with one
message and position, whichever load path reads it.

### Resolver (`src/resolver/`)

Turns the text of a plain scalar into a type. A `Resolver` trait has two
implementations, `yaml12.rs` (the default core schema) and `yaml11.rs`
(`yes`/`no` booleans, `0777` octals, sexagesimal numbers). `Schema` picks one:
YAML 1.2, YAML 1.1, or YAML 1.1 with PyYAML's boolean set
(`OPT_PYYAML_COMPAT`). A document's own `%YAML` directive picks the version for that
document over the caller's choice (`src/version.rs`), except under
`OPT_PYYAML_COMPAT`, which reads YAML 1.1 whatever the directive says, as
PyYAML does. The scanner and parser only hand the directive through. `timestamp.rs` resolves dates when timestamps are on,
and `bigint.rs` carries integers too large for an `i64`. This is
[ADR-004](https://github.com/frenck/yamlrocks/blob/main/adr/004-single-parser-with-dual-resolver-for-yaml-1-1-1-2.md):
a single parser with a dual resolver.

## The two decode paths, and why

### Fast path (`src/decode/`, `src/encode/`)

The decoder (`decoder.rs`) pulls events from the parser and builds a compact
`Value` tree (an internal enum) as they come, which is then materialized into
Python objects. An alias shares its anchored node in the tree
(`Value::Shared`), and still becomes a Python object of its own. Merge keys
(`<<`) are resolved here (`merge.rs`), except in a mapping whose merge source
has a tag a handler resolves: that one merges as it materializes, once the
handler ran.

This path stays allocation-light. Scalar text is a `Cow<'input, str>` that
borrows from the input unless it needs unescaping or unfolding
([ADR-013](https://github.com/frenck/yamlrocks/blob/main/adr/013-zero-copy-scalar-scanning-with-cow-input-str.md)),
and `'input` threads through the events and the `Value` tree, so a string is
first copied when it becomes a Python object. Comments are never copied.

`src/encode/` is the reverse for `dumps`: a `Value` tree, built from Python
objects, written as YAML bytes. `json.rs` writes the same tree as JSON for
`to_json`.

### Round-trip path (`src/roundtrip/`)

The composer (`composer.rs`) pulls the same events and builds a rich `YamlNode`
AST (`ast.rs`), carrying comments, scalar styles, anchors, and include markers.
A post-pass reattaches comments to nodes by source position
([ADR-011](https://github.com/frenck/yamlrocks/blob/main/adr/011-reattach-comments-by-source-position-in-a-post-pass.md)):
a comment above a node becomes its head comment, a comment trailing a value on
the same line becomes its inline comment. `document.rs` backs the Python
`YAMLRocksDocument`, `YAMLRocksDocumentView`, and `YAMLRocksNode` types, and
`upgrade.rs` implements `yamlrocks.upgrade()` on top of this AST.

`to_yaml()` writes a document back in one of three ways (`root_bytes` in
`document.rs`):

- **Unmodified**: the cached source comes back as it was loaded.
- **Edited**: `replace_in_source` (`splice.rs`) writes each edit into the
  source: a new value over the old one's text, a deleted entry's lines skipped,
  an added entry on lines of its own. Everything else is copied as typed.
- **An edit that does not fit**: `emit_changed_documents_in_place` (`emit.rs`)
  copies each unchanged document of the stream as its source text, splices a
  changed one where its edits fit, and has the emitter rebuild it from the tree
  where they do not.

With no cached source, for example after deleting a whole document, the emitter
rebuilds the whole stream. A rebuild keeps comments, styles, and include
directives, but normalizes the layout. `save()` writes the root file only when
root-level content changed or a path is given, and an included file only when
its own content changed. A file an earlier `save()` of the same document wrote
is written again on every later one, so an edit that is set back reaches the
file too.

The cached source has a catch for tests. A Python test that asserts
`doc.to_yaml() == raw` on an untouched document proves the source was stored,
not that the emitter works. `src/roundtrip/fidelity.rs` runs the emitter itself
(`compose_stream_with`, then `emit_stream_with`) over the curated corpus in
`tests/data/corpus` and asserts every file comes back byte for byte. The same
check over the YAML test suite cases is there too, but ignored: the suite's
odd layouts still lose formatting in a rebuild, and that test tracks the gap.

Every read of the AST as Python data goes through one walk, `NodeReader` in
`read.rs`: `to_dict()` and the views, annotated loads, and include loads. It
follows aliases (one object per anchor), applies `<<` merges (by the rules all
paths share, in `src/merge_plan/`), reads mapping keys, and hands custom tags to
the load's tag handlers. What it builds for each node is up to its sink: plain
`dict`/`list`/scalars, or the annotated types (`src/ffi/convert/annotate.rs`).

An annotated load hands the document over as data, so it must reject what
`loads` rejects. The composer then also holds it to the decoder's data rules
(`data_rules.rs`): the alias expansion budget, and complex keys under
`OPT_REJECT_COMPLEX_KEYS`, checked as its walk reaches each alias and key, with
the decoder's error at the same position.

### How the two paths compare

Both paths pull from the one parser, so a grammar or stream error is the same
error at the same position on either
([ADR-022](https://github.com/frenck/yamlrocks/blob/main/adr/022-one-pull-parser-for-every-reader.md)).
The data rules are the fast path's own. A round-trip document keeps an alias
as a reference, so it loads an alias bomb that `loads` refuses; read as data
it shares one object per anchor and charges the budget only for what it
copies.
What a document means as data is shared as well
([ADR-023](https://github.com/frenck/yamlrocks/blob/main/adr/023-one-reading-of-data.md)):
key identity, the `<<` rules, and one walk from the AST to Python. The fast
path keeps its own tree and walker for speed, and is the reference the others
are held to, by `tests/core/test_data_paths_agree.py` and the `load_paths` fuzz
target. ADR-023 lists the differences that remain. The main ones: plain `loads`
gives every alias a copy of its own where the other paths share one object per
anchor, and a round-trip document leaves out the empty documents of a stream.
It keeps tags and keys as written, so `OPT_ROUND_TRIP` refuses a `tag_handler`
and `OPT_REJECT_COMPLEX_KEYS` at the call.

## Shared modules

A few modules at the top of `src/` serve both paths, so a rule lives once:

- `emit_util.rs`: the scalar writer both emitters use (quoting, float spelling,
  when a key needs the explicit `?` form), so their output cannot drift apart.
- `scalar_key.rs`: when two scalar keys are the same key, following the Python
  `dict` the mapping becomes. Duplicate-key checks, merges, and round-trip key
  lookups all use it.
- `merge_plan/`: the `<<` rules. `Merge` builds a merged mapping, and
  `ranked_entries` answers the same question for a view without copying.
- `key_text.rs`: a mapping key as short text for duplicate-key errors and
  warnings, written the same on both readers.
- `stack.rs`: recursive walks run through `guard`, which grows the native stack
  on demand (a fresh 32 MiB segment when under 100 KiB is left). A thread-pool
  worker or a musl thread (about 128 KiB) could otherwise overflow before the
  depth cap fires, and a stack overflow is no panic: it kills the process.
  Deep `Value` trees are dropped iteratively (`drop_value_tree`), and a
  `YamlNode` frees its children on a guarded stack. Python code must not run on
  a grown segment: CPython 3.14.0 aborts the process, and other versions lose
  their protection against C recursion. So a conversion asks `on_grown_segment`
  right before it runs a callback or converts an object by a method of its own,
  and raises a depth error there. A method that CPython calls on its own
  inside a C API call, like the `__hash__` of a key or the `__iter__` of a
  `list` subclass, is not looked for. The `represent` path calls into Python for
  every value, so it never grows and checks the headroom instead
  (`python_call_headroom`).
- `limits.rs`: every hard limit, in one place (see below).
- `safe_io.rs`: the atomic file writes behind `save()` and `dump_includes()`,
  which replace a symlink at the target instead of following it.

## PyO3 FFI materialization (`src/ffi/`)

The PyO3 module lives here:

- `mod.rs`: the `#[pyfunction]` entry points, registered on the module in
  `src/lib.rs`: `loads`, `loads_all`, `dumps`, `to_json`, `schema_ref`,
  `yaml_version`, `dump_includes`, and `dump_includes_map`. Private ones check
  arguments for the Python wrappers (`_check_option`, `_check_document_save`)
  or let tests skip the cached source (`_dumps_from_tree`,
  `_dump_includes_map_from_tree`). When a load needs the composer, `loads` hands
  over to `loads_roundtrip` or `loads_via_ast`. The public `load`, `load_all`,
  `dump`, and `upgrade` are thin Python wrappers in
  `pysrc/yamlrocks/__init__.py`.
- `convert/`: between the `Value` tree and Python objects.
  `value_to_python_with` in `convert/decode.rs` builds containers with raw
  CPython calls (`PyList_New` and `PyList_SET_ITEM`, `PyDict_New` and
  `PyDict_SetItem`). `convert/encode.rs` is the reverse for `dumps`, borrowing
  each string's text from its `str`. `convert/annotate.rs` is the annotated sink
  of `NodeReader`.
- `represent.rs`: the `represent` callback of `dumps`
  ([ADR-021](https://github.com/frenck/yamlrocks/blob/main/adr/021-emitter-represent-protocol-for-dumps.md)).
  It lowers Python objects to a `YamlNode` tree (through the descriptors
  `YAMLRocksScalar`, `YAMLRocksSequence`, and `YAMLRocksMapping`) and writes it
  with the round-trip emitter, which makes that a `dumps` emitter too. A
  callback that defers on every value must give what plain `dumps` gives, byte
  for byte: `test_deferred_output_matches_plain_dumps` in
  `tests/features/test_represent.py` sweeps that across types, positions, and
  options. The few accepted differences are listed there: a shared object gets
  an anchor, a tagged key takes the explicit `?` form, and under
  `OPT_SORT_KEYS` a key that needs converting (a date, a `Decimal`, an `Enum`)
  keeps its input order.
- `types.rs`: the `#[pyclass]` types `YAMLRocksTag` and the annotated
  containers `YAMLRocksAnnotatedDict`/`YAMLRocksAnnotatedList`. The annotated
  `str`, `int`, and `float` types are pure-Python subclasses, and
  `YAMLRocksTreeNode` lives in `roundtrip/tree.rs`.

The decode and encode hot paths drop to raw `pyo3-ffi` for list and dict
materialization, exact-type dispatch, and direct iteration
([ADR-012](https://github.com/frenck/yamlrocks/blob/main/adr/012-pyo3-ffi-materialization-pass-for-the-fast-paths.md)).
High-level PyO3 is kept only where it makes the structure-preserving
`YAMLRocksDocument` proxies and the `dict`/`list` subclasses memory-safe and
tractable
([ADR-009](https://github.com/frenck/yamlrocks/blob/main/adr/009-start-on-high-level-pyo3-defer-pyo3-ffi-to-a-performance-pass.md),
which supersedes the original low-level `pyo3-ffi` plan in
[ADR-002](https://github.com/frenck/yamlrocks/blob/main/adr/002-use-pyo3-ffi-low-level-instead-of-high-level-pyo3.md)).

## Includes (`src/include/`)

Resolves the `!include` and `!include_dir_*` family (gated by `OPT_INCLUDES`),
plus `!secret` (gated by `OPT_SECRETS`) and `!env_var` (gated by `OPT_ENV_VAR`).
A `ResolveTags` struct threads which tags are enabled through the include
resolver, so each tag is inert unless its flag is set. Each resolved node's span
records the file it came from, which is what lets round-trip `save()` and
`dump_includes()` write an edit back to the correct source file.

A path is confined to the include base twice: `confine` checks it before anything
is opened, and `confined_read.rs` checks the file that was opened, which a
directory swapped in between cannot change anymore. `real_path.rs` holds the one
platform-specific question behind that: where an open file really is. Where a
platform cannot answer it, the first check is all there is (see
[security](/reference/security/)). The document
keeps the canonical include base, and `confine_write_back` checks every included
file against it before the first write. Include cycles
(`a.yaml -> b.yaml -> a.yaml`) are detected and rejected before recursing.

## Schema (`src/schema/`)

A focused JSON Schema validator (`mod.rs`) that runs against the AST, so a
validation error carries the precise line and column of the offending node rather
than a path-only message. `directive.rs` reads the in-file
`yaml-language-server` schema reference.

## Security and limits

Untrusted input is bounded at several points (see
[security](/reference/security/)). Every hard limit is defined in
`src/limits.rs`; the module that enforces a limit owns the check and its error.

- **Nesting depth** is capped at `MAX_DEPTH = 1000`. The parser holds every
  collection to it on every load path, and the scanner holds flow collections
  to it as it opens them. Writing a Python object (`dumps`, `represent`, or an
  assignment into a round-trip document) stops at the same depth
  (`MAX_OBJECT_DEPTH`), so what is written can be read back.
- **Alias expansion** is bounded by a node budget, `MAX_NODES = 10_000_000`.
  The decoder charges an alias for every node it expands to
  (`src/decode/decoder.rs`), so a "billion laughs" document is rejected instead
  of exhausting memory, and merges an anchored node once for all its aliases
  (`src/decode/merge.rs`). Annotated loads (`src/roundtrip/data_rules.rs`) and
  schema validation count the same way. A round-trip read shares one object
  per anchor (`src/roundtrip/anchors.rs`), but still charges every alias it
  reads what the alias expands to, as the decoder does, so it refuses what
  `loads()` refuses. What it copies (`<<` merges, collection keys) is charged
  to the same bound. `detach()`, `secrets.yaml` and the assignment of a parsed
  node, which write a copy out, are held to `MAX_ALIAS_NODES = 1_000_000`. Past
  a budget, a call raises; none hands back partial data.
- **Includes**: cycles are rejected, a chain of includes is at most
  `MAX_INCLUDE_DEPTH = 50` files deep, and one load expands at most
  `MAX_INCLUDE_EXPANSIONS = 10_000` files, which stops a lattice of files that
  each include the next one twice (`src/include/mod.rs`). A directory listed
  for an `!include_dir_*` counts toward that same number, and one load looks at
  no more than `MAX_INCLUDE_DIR_ENTRIES = 1_000_000` directory entries, which
  stops a walk through directories that link to each other. Every expansion of a
  file after its first is charged the nodes it adds, to the same `MAX_NODES`
  budget as the aliases (`src/include/repeats.rs`).
- **Schema references**: a chain of `$ref` stops after `MAX_REF_DEPTH = 128`
  hops, and one validation follows at most `MAX_REF_FOLLOWS = 100_000`
  (`src/schema/mod.rs`).
- **Implicit keys** are at most `MAX_IMPLICIT_KEY_CHARS = 1024` characters, as
  the YAML spec sets.
- **No arbitrary object construction**: tags never instantiate Python objects.
  Unknown tags keep their underlying scalar unless a `tag_handler` or
  `OPT_PASSTHROUGH_TAG` opts in.

## Design records

The reasoning behind the major choices (custom parser over saphyr-parser, bytes
output from `dumps`, dual resolver, annotated `dict`/`list` subclasses,
position-based comment attachment, the PyO3 strategy, one pull parser, one
reading of data) is recorded as ADRs in
[the `adr/` folder](https://github.com/frenck/yamlrocks/tree/main/adr).
Start there before proposing a structural change.

## See also

- [Security](/reference/security/): the limits above, from a user's view.
- [Round-trip editing](/guides/round-trip/): the feature the round-trip path
  exists to serve.
- [Includes](/guides/includes/): the include and write-back model.
