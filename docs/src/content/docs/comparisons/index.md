---
title: How YAMLRocks compares
description: YAMLRocks versus every major Python YAML library at a glance, with benchmarks.
---

The Python YAML ecosystem has long forced a choice: **PyYAML** (fast with the C
loader, but YAML 1.1 only, no comments, no round-trip) or **ruamel.yaml**
(YAML 1.2 with comments and round-trip, but pure Python and slow). YAMLRocks
refuses the trade-off. It is Rust-fast _and_ round-trip capable, with native
includes, schema validation, and source tracking on top.

## At a glance

|                                       |      PyYAML      | ruamel.yaml  |       YAMLRocks        |
| ------------------------------------- | :--------------: | :----------: | :--------------------: |
| YAML 1.2                              |        No        |     Yes      |        **Yes**         |
| Implementation                        |    C + Python    | Pure Python  |        **Rust**        |
| Parse speed                           |     C loader     |     slow     | **7-12x vs PyYAML C**  |
| Dump speed                            |     C dumper     |     slow     | **24-27x vs PyYAML C** |
| Comments preserved                    |        No        |     Yes      |        **Yes**         |
| Byte-for-byte round-trip (unmodified) |        No        |    Close     |        **Yes**         |
| Native `!include` (+ write-back)      |        No        |      No      |        **Yes**         |
| JSON Schema validation                |        No        |      No      |        **Yes**         |
| Source line/column                    |        No        |   partial    |        **Yes**         |
| Safe by default (no code exec)        | No (`yaml.load`) | Yes (`safe`) |        **Yes**         |
| Bytes output (no extra encode)        |        No        |      No      |        **Yes**         |
| Free-threaded (nogil) safe            |        No        |      No      |        **Yes**         |

## Performance headline

Release-build benchmarks (`python bench/bench.py`), showing how many times
faster YAMLRocks is:

- **Parsing**: ~7-12x faster than PyYAML's C loader; ~108-156x faster than
  pure-Python ruamel.yaml and ~18-32x faster than ruamel.yaml with its C
  extension (`ruamel.yaml.clib`).
- **Serializing**: ~24-27x faster than PyYAML's C dumper; ~259-287x faster than
  pure-Python ruamel.yaml and ~74-86x faster than ruamel.yaml with its C
  extension.
- **Split configs with `!include`**: for hundreds of files, ~3x faster than a
  PyYAML `!include` constructor on the C loader (`CSafeLoader`), and ~19x faster
  than the same constructor on the pure-Python `SafeLoader`.

These are ratios, not absolute times, and they vary with payload shape and
hardware. Run `python bench/bench.py` on your own machine to reproduce them. The
[performance guide](/guides/performance/) states the machine, versions, and
method behind them, explains where the speed comes from, and shows how to
measure your own workload.

## The whole field

The Python YAML ecosystem is larger than PyYAML and ruamel. There are newer
Rust-backed parsers and pure-Python contenders too. YAMLRocks leads the field on
both load and dump. Indicative wall-clock times from `python bench/compare.py`
(release build, whole payload set, fastest first; ruamel.yaml (C) is its `safe`
mode with `ruamel.yaml.clib` installed):

| Library            |  Impl  |     load |      dump |
| ------------------ | :----: | -------: | --------: |
| **YAMLRocks**      |  Rust  |  ~1.6 ms |   ~0.7 ms |
| yaml-rs            |  Rust  |  ~2.1 ms |   ~1.2 ms |
| ryaml              |  Rust  |  ~2.2 ms |   ~1.4 ms |
| fast-yaml          |  Rust  |  ~3.6 ms |   ~1.8 ms |
| py-yaml12          |  Rust  |  ~3.7 ms |   ~2.3 ms |
| PyYAML (C)         |   C    | ~16.4 ms |  ~16.1 ms |
| ruamel.yaml (C)    |   C    |   ~43 ms |    ~54 ms |
| yamlium            | Python |   ~72 ms |    ~11 ms |
| PyYAML (pure)      | Python |  ~177 ms |   ~109 ms |
| oyaml              | Python |  ~176 ms |   ~109 ms |
| ruamel.yaml (pure) | Python |  ~264 ms |   ~201 ms |
| strictyaml         | Python |  ~1.36 s | no dumper |

Speed is only half of it. The Rust rivals differ in what they get right: yaml-rs,
py-yaml12, and ryaml leave `<<` merge keys unresolved, and yaml-rs, py-yaml12, and
fast-yaml misread a bare `0777` as the integer `777`. YAMLRocks is the fastest,
and the only one verified against the entire official YAML test suite.

## How to choose

- Coming from **PyYAML** (or **oyaml**, which is just PyYAML with ordered dicts)?
  Read [YAMLRocks vs PyYAML](/comparisons/vs-pyyaml/) and
  [vs oyaml](/comparisons/vs-oyaml/).
- Coming from **ruamel.yaml** for its round-trip fidelity, but tired of pure
  Python speed? Read [YAMLRocks vs ruamel.yaml](/comparisons/vs-ruamel/).
- Comparing the newer **Rust** parsers? Read
  [vs yaml-rs](/comparisons/vs-yaml-rs/),
  [vs fast-yaml](/comparisons/vs-fast-yaml/),
  [vs ryaml](/comparisons/vs-ryaml/), and
  [vs py-yaml12](/comparisons/vs-py-yaml12/).
- Looking at pure-Python **round-trip or safety** libraries? Read
  [vs yamlium](/comparisons/vs-yamlium/) and
  [vs strictyaml](/comparisons/vs-strictyaml/).

Every page carries a benchmark, a feature matrix, side-by-side code, and an
honest account of where the other library fits.

## See also

- [Migrating from PyYAML](/getting-started/migrating-from-pyyaml/) and
  [Migrating from ruamel.yaml](/getting-started/migrating-from-ruamel/).
- [Performance](/guides/performance/): the benchmark methodology.
- [Round-trip editing](/guides/round-trip/): the feature that sets YAMLRocks apart
  from PyYAML and on par with ruamel.
