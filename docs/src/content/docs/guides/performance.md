---
title: Performance
description: How fast YAMLRocks is, why, and how to get the most from it.
---

YAMLRocks is built for speed from the ground up: a custom Rust scanner and parser,
zero-copy scalar borrowing, direct Python object construction through the CPython
API, interned mapping keys, and a release profile tuned with fat LTO. The result
is a library that is faster than PyYAML's C loader on every operation and one to
two orders of magnitude faster than the pure-Python libraries.

Run `python bench/bench.py` in the repository to reproduce these numbers on your
own machine. The figures below come from a release build and are indicative.
Your hardware, payload, and Python version will move them around.
[How these numbers were measured](#how-these-numbers-were-measured) lists the
machine, the versions, and the method.

## Across the field

Loading and dumping a representative set of payloads once, across ten YAML
libraries. Lower is faster, and the scale is logarithmic, so each gridline is 10x.

![Parsing throughput across libraries: YAMLRocks is fastest, ahead of the other Rust-backed libraries (yaml_rs, ryaml, fast-yaml, py-yaml12), PyYAML's C loader, and far ahead of the pure-Python libraries.](/benchmarks/load.svg)

![Serializing throughput across libraries: YAMLRocks is fastest, ahead of the other Rust-backed libraries (yaml_rs, ryaml, fast-yaml, py-yaml12), yamlium, PyYAML's C dumper, and the pure-Python libraries.](/benchmarks/dump.svg)

YAMLRocks leads on both. The closest contenders are the other Rust-backed parsers
(`yaml_rs`, `ryaml`, `py-yaml12`), and the comparison is not quite like for like:
none of them apply YAML merge keys (a `<<` is left as a literal key); `ryaml` and
`yaml_rs` reject a duplicate key outright where YAMLRocks (and PyYAML) keep the
last; `ryaml` errors on an integer larger than 64 bits and `py-yaml12` returns it
as a lossy float. `oyaml` is PyYAML with ordered dicts, so it tracks pure-Python
PyYAML exactly. `strictyaml` is deliberately restrictive (it rejects flow style
and returns every scalar as a string) and has no general dumper, so it appears in
the parsing chart only.

Regenerate the charts with `just charts`, which builds a release extension first
(a debug build is several times slower, and would understate YAMLRocks against
the other libraries' release wheels).

## Headline numbers

Every figure below is how many times **faster YAMLRocks is** than the named library.

- **Parsing**: YAMLRocks is **~7-12x faster than PyYAML's C `CSafeLoader`**,
  ~67-95x faster than pure-Python PyYAML, ~108-156x faster than pure-Python
  ruamel.yaml (~18-32x with its C extension, `ruamel.yaml.clib`), and ~24-37x
  faster than yamlium.
- **Serializing**: YAMLRocks is **~24-27x faster than PyYAML's C `CSafeDumper`**,
  ~120-137x faster than pure-Python PyYAML, ~259-287x faster than pure-Python
  ruamel.yaml (~74-86x with its C extension), and ~14-18x faster than yamlium.
- **Native includes**: for configurations split across hundreds of files, the
  Home Assistant startup and reload pattern, YAMLRocks is **~3x faster** than a
  PyYAML `!include` constructor on the C loader (`CSafeLoader`), and ~19x faster
  than the same constructor on the pure-Python `SafeLoader`.

These ranges span the four payloads in the tables below. Most environments
without `libyaml` installed fall back to pure-Python PyYAML, which is where the
largest gap shows. ruamel.yaml's round-trip mode always runs as pure Python; the
C extension only speeds up its `safe` mode.

### On real files and harder shapes

The gap to PyYAML's C loader and dumper depends on what the YAML looks like.
Over the [real-world corpus](/verification/real-world-corpus/) (about 24,000
configuration files; for loads, only the files both libraries accept; for dumps,
everything YAMLRocks loads) and on a few shapes beyond the four payloads above:

| Measured on                       | `loads` vs PyYAML (C) | `dumps` vs PyYAML (C) |
| --------------------------------- | --------------------: | --------------------: |
| The four payloads in the tables   |                ~7-12x |               ~24-27x |
| Real-world corpus, all files      |                  ~11x |                  ~24x |
| Real-world corpus, median file    |                   ~8x |                  ~22x |
| 500 tiny maps                     |                  ~11x |                  ~31x |
| 500 long strings, plain or quoted |                 ~7-9x |                  ~13x |
| 500 floats                        |                  ~10x |                  ~11x |
| 500 literal block scalars         |                 ~4.4x |                  ~10x |

In a 2,000-file sample of the corpus, YAMLRocks loaded every file faster than
PyYAML's C loader, and dumped 1,992 of them faster than its C dumper; on the
other 8, the two were within 1% of each other.

## Parsing (`loads`)

How many times faster YAMLRocks is at parsing each payload:

| Payload               | vs PyYAML (C) | vs PyYAML (pure) | vs ruamel (pure) | vs ruamel (C) |  vs yamlium |
| --------------------- | ------------: | ---------------: | ---------------: | ------------: | ----------: |
| small (10 lines)      |    ~8x faster |      ~67x faster |     ~109x faster |   ~31x faster | ~29x faster |
| medium (k8s manifest) |    ~9x faster |      ~84x faster |     ~132x faster |   ~25x faster | ~33x faster |
| large (500 items)     |   ~12x faster |      ~95x faster |     ~156x faster |   ~32x faster | ~37x faster |
| deep (30 levels)      |    ~7x faster |      ~73x faster |     ~108x faster |   ~18x faster | ~24x faster |

## Serializing (`dumps`)

How many times faster YAMLRocks is at serializing each payload:

| Payload | vs PyYAML (C) | vs PyYAML (pure) | vs ruamel (pure) | vs ruamel (C) |  vs yamlium |
| ------- | ------------: | ---------------: | ---------------: | ------------: | ----------: |
| small   |   ~25x faster |     ~121x faster |     ~259x faster |   ~86x faster | ~14x faster |
| medium  |   ~27x faster |     ~137x faster |     ~287x faster |   ~82x faster | ~17x faster |
| large   |   ~25x faster |     ~121x faster |     ~278x faster |   ~85x faster | ~18x faster |
| deep    |   ~24x faster |     ~120x faster |     ~263x faster |   ~74x faster | ~14x faster |

yamlium emits comparatively quickly, so its dump gap is the smallest in the
table, but YAMLRocks still leads on every shape `bench.py` measures; the closest
is ~8x, on 500 floats and on arrays of 500 long strings.

## Includes (Home Assistant-style split config)

How many times faster YAMLRocks's native include resolver is than the same
PyYAML `!include` constructor, built on the C loader (`CSafeLoader`) and on the
pure-Python loader (`SafeLoader`). Each included file is about ten lines.

| Files | vs constructor on C loader | vs constructor on pure loader |
| ----- | -------------------------: | ----------------------------: |
| 50    |               ~2.9x faster |                   ~19x faster |
| 200   |               ~3.0x faster |                   ~19x faster |
| 500   |               ~3.0x faster |                   ~19x faster |

The constructor approach goes back through Python once per file and builds a new
loader for each. YAMLRocks resolves the whole include graph in Rust in a single
pass, so the gap holds steady as the file count grows.

## Why it is fast

The speed is not one trick; it is a stack of decisions that each remove work from
the hot path.

- **A custom Rust scanner and parser.** There is no general-purpose dependency to
  fight. The scanner is tuned for the shapes real configs use (short keys, plain
  scalars, repetitive structure), so the common cases stay on the fast path.
- **Zero-copy scalar borrowing.** A single-line plain scalar that needs no
  unescaping is read directly out of the input buffer rather than copied into a
  fresh allocation. The bytes you passed in _are_ the scalar, right up until a
  Python `str` is built from them.
- **Direct Python object construction.** Plain `loads` skips the rich round-trip
  AST (the one that preserves comments, styles, and spans). It resolves events
  into a lean Rust `Value` tree and builds the Python `dict`s and `list`s from it
  with raw CPython calls (`PyList_New` + `PyList_SET_ITEM`, `PyDict_New` +
  `PyDict_SetItem`), avoiding the per-element overhead of `append`/`__setitem__`.
- **Interned, cached mapping keys.** Repeated keys (the norm in configuration,
  where every list item shares the same fields) are interned once per document and
  reused, so the intern-table lookup happens once per distinct key rather than per
  occurrence. That cuts allocations and makes later dictionary lookups faster.
- **A tuned release profile.** The release build uses `lto = "fat"`,
  `codegen-units = 1`, and `opt-level = 3`, letting the optimizer inline across
  the whole crate.

## Getting the most from it

- **`bytes` or `str`, either is fine.** A `str` costs one extra encode pass,
  which did not show up in measurement (0 to 3% on the benchmark payloads).
- **Write `dumps` output directly.** `dumps` returns `bytes`, so you can write it
  to a file or socket without an extra `.encode()`.

```python
import yamlrocks

source = """
name: app
port: 8080
"""

data = yamlrocks.loads(source)
payload = yamlrocks.dumps(data)  # already bytes
with open("out.yaml", "wb") as f:  # note "wb"
    f.write(payload)
```

- **Use the fast path, not round-trip, unless you need comments.** Plain
  `loads`/`dumps` skip building the rich `YAMLRocksDocument` tree. Reach for
  `OPT_ROUND_TRIP` only when you actually need to preserve comments and layout.
- **Prefer native includes.** For split configurations, `OPT_INCLUDES` resolves
  the whole graph in Rust: ~3x faster than a hand-rolled `!include` constructor
  on PyYAML's C loader, ~19x faster than one on its pure-Python loader.
- **Build a release wheel.** Install from PyPI (`pip install yamlrocks`) or build
  with `maturin build --release`. Debug builds are many times slower; never
  benchmark one.

## How these numbers were measured

The tables on this page and on the [comparison pages](/comparisons/) were
measured in December 2026 on one machine: an AMD Ryzen 7 3700X running Linux,
with Python 3.14.10 and YAMLRocks built from source in release mode at commit
`86ed469`. The other
libraries were PyYAML 6.0.5 (with `libyaml`), ruamel.yaml 0.19.1 with
ruamel.yaml.clib 0.2.15, yamlium 0.3.1, ryaml 0.6.0, py-yaml12 0.2.1, yaml-rs
0.1.6, fastyaml-rs 0.8.0, oyaml 1.0, and strictyaml 1.7.3.

- The ratio tables (per payload, includes, and corpus) each ran in a single
  process pinned to one CPU core. YAMLRocks and the other library took turns,
  round by round: seven rounds (five for the slowest pure-Python libraries),
  each a loop of at least half a second. A ratio is the other library's fastest
  round divided by YAMLRocks's fastest round.
- The per-payload tables use the payloads in `bench/bench.py`.
- The corpus numbers load every file into memory first, so no file I/O is timed.
- The charts, and the millisecond tables on the comparison pages, come from one
  run of `bench/compare.py`. It times the whole payload set in one call, with
  `str` input for every library, goes over the field three times, and keeps each
  library's fastest time. The charts print the library versions.

The numbers depend on the machine, the Python build, and the YAML. Reproduce
them with the harness in the repository:

```bash
just bench          # bench/bench.py: per-payload loads, dumps, and includes
just bench-corpus   # bench/corpus_bench.py: loads over the real-world corpus
just charts         # bench/compare.py across the field, redrawn as the charts
```

`just charts` builds the release extension itself. For the other two, build it
first with `just develop`. The benchmark dependency groups do not install
ruamel.yaml's C extension; add it with `uv pip install ruamel.yaml.clib` to get
the ruamel.yaml (C) rows.

`bench.py` measures each library in turn rather than alternating them, so on a
busy machine its ratios drift; pin it to one core (`taskset -c 2`) and rerun if
two runs disagree. `bench.py` reports ruamel.yaml both ways, pure Python and,
when `ruamel.yaml.clib` is installed, with the C extension. Run the harness on the machine and Python build you care about; numbers from
someone else's machine are only a rough guide.

### Measurements outside the harness

A few figures in these docs came from one-off scripts that are not in the
repository, so the recipes above do not reproduce them. They used the same
machine, versions, and paired timing as the ratio tables:

- **Corpus dumps and per-file medians.** `corpus_bench.py` only compares loads
  against PyYAML's C loader. The dump ratio is `yamlrocks.dumps` against
  `yaml.dump(..., Dumper=CSafeDumper)` over everything YAMLRocks loads from the
  corpus. The per-file figures are from a seeded sample of 2,000 files, each
  file timed with the two libraries taking turns.
- **yaml-rs on the corpus.** `yamlrocks.loads` against `yaml_rs.loads` over the
  22,713 corpus files both accept. The per-file median and the share of files
  yaml-rs wins are from a seeded sample of 3,000 of them.
- **ruamel.yaml round-trip.** `yamlrocks.loads(data, option=OPT_ROUND_TRIP)`
  against `YAML(typ="rt").load` on the `bench.py` payloads.
- **Annotated loads on Home Assistant configurations.**
  `yamlrocks.loads(data, option=OPT_ANNOTATED)` against a PyYAML `CSafeLoader`
  subclass whose mapping, sequence, and string constructors return `dict`,
  `list`, and `str` subclasses carrying the file name and line number. Measured
  over the 1,506 files under the corpus's `home-assistant` directory that both
  accept; no includes or secrets were resolved.
- **`bytes` against `str` input.** `yamlrocks.loads` on each `bench.py` payload
  as `bytes` and as the decoded `str`.

## Free-threaded Python (nogil)

YAMLRocks is free-threaded safe. On a free-threaded (nogil) CPython build, parsing
and serializing run without holding the GIL, so multiple threads can load and
dump YAML in parallel and actually use multiple cores. There is no special flag
to set: the same `loads`/`dumps` calls scale across threads on a free-threaded
interpreter.

Sharing one object between threads is safe too, with two things to know:

- `dumps` of a `dict` that another thread is changing writes the entries that
  `dict` held at one moment. It does not fail halfway. That holds for each
  `dict` on its own: a nested `dict` or `list` is read when `dumps` gets to it,
  so the output as a whole can mix states from different moments.
- A call that changes a round-trip document needs the document to itself. A
  call that arrives on another thread while that is not possible raises
  `RuntimeError` and changes nothing, instead of waiting. Give each thread its
  own document, or guard a shared one with a lock.

## See also

- [Loading YAML](/guides/loading/) and [Dumping YAML](/guides/dumping/).
- [Includes](/guides/includes/): the native `!include` resolver.
- [Comparisons](/comparisons/): YAMLRocks against PyYAML and ruamel.yaml.
- [Architecture](/contributing/architecture/): how the parser is built.
