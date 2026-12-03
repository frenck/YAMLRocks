# Contributing to YAMLRocks

Thanks for your interest in improving YAMLRocks! This guide covers the local
development workflow.

> [!IMPORTANT]
> Using AI tools to help with a contribution is fine, but you must review and
> understand everything you submit and be able to explain it in your own words.
> Read the [AI Policy](AI_POLICY.md) before opening a pull request or issue:
> autonomous agents are not allowed, and unreviewed AI output will be closed.

## Development setup

You need a [Rust toolchain](https://rustup.rs/) and [uv](https://docs.astral.sh/uv/).
uv manages the Python version, the virtual environment, and every dependency from
`pyproject.toml` (locked in `uv.lock`), so there is nothing to install by hand.

```bash
# Install all development dependencies into a managed virtual environment.
uv sync

# Build and install the extension in development mode (rerun after Rust changes).
uv run maturin develop
```

Prefix project commands with `uv run` so they use the managed environment, e.g.
`uv run pytest`. Dependency versions live only in `pyproject.toml`; CI installs
the same groups with `uv sync`, so there is no second place to keep in step.

### Task runner

Common tasks are wrapped in a [`just`](https://github.com/casey/just) `justfile`,
so you rarely need to remember the underlying commands. `just` ships with the dev
dependencies (the `rust-just` wheel), so no separate install is needed:

```bash
uv sync                      # installs deps, including just
source .venv/bin/activate    # so `just` is on PATH

just                         # list every task
just develop                 # build the extension (rerun after Rust changes)
just test                    # run the suite (just test -k anchors to filter)
just check                   # the full local gate: lint, types, clippy, tests, docs
```

Without activating the venv, prefix any recipe with `uv run --no-sync`, e.g.
`uv run --no-sync just test`. The recipes call the same commands documented below,
so the rest of this guide still applies if you prefer running them directly.

## Running the tests

The test suite always runs under a memory cap (see `tests/conftest.py`). During
development it is good practice to add a shell-level guard as well:

```bash
uv run pytest
# or, with explicit guards:
timeout 120 bash -c 'ulimit -v 3000000; uv run pytest'
```

The suite includes the [YAML test
suite](https://github.com/yaml/yaml-test-suite), snapshot tests, fuzz tests, and
memory-leak checks. The YAML test suite lives in a git submodule (under
`tests/data/yaml_test_suite/cases`), so the compliance category auto-skips unless
you check it out:

```bash
git submodule update --init tests/data/yaml_test_suite/cases
```

### Rust unit tests

The pure-Rust engine (scanner, parser, resolver, decode, encode, and the
include/schema helpers) carries direct unit tests alongside the Python suite,
which covers the PyO3 boundary on top. They need no Python and run fast:

```bash
cargo test --lib        # or: just test-rust
```

### Real-world configs

A dedicated `realworld` category parses large public configurations across
ecosystems (Home Assistant, ESPHome, Ansible, Kubernetes, Docker Compose) and
asserts every file parses and round-trips byte-for-byte. The configs are git
submodules, so they are opt-in:

```bash
# Fetch the config repos once.
git submodule update --init

# Run just this category.
uv run pytest tests/realworld -m realworld
```

Without the submodules checked out the category auto-skips, so a plain `pytest`
stays green. A parse or round-trip failure on valid YAML is a parser bug to fix:
see `tests/realworld/README.md` before adding a file to the xfail list.

### Coverage

The Rust core is exercised both by its own unit tests and, end-to-end, through
the Python test suite. Coverage is measured by instrumenting the build with
[`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov) and running both
`cargo test` and `pytest` against the instrumented build:

```bash
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov

# Apply the instrumentation environment to the current shell.
source <(cargo llvm-cov show-env --sh)
cargo llvm-cov clean --workspace

# Run the Rust unit tests, then build instrumented and run the Python suite.
cargo test --lib
uv run --no-sync maturin develop
uv run --no-sync python -m pytest

# Print a line-coverage summary.
cargo llvm-cov report --summary-only
```

Check out the real-world submodules first (`git submodule update --init`) for a
representative number; CI enforces a line-coverage floor of 90% via
`cargo llvm-cov report --fail-under-lines 90`, and uploads the Cobertura report
to Codecov (needs a `CODECOV_TOKEN` repository secret) and to GitHub code
quality.

## Benchmarks

There are two layers of performance tooling:

- `bench/bench.py` is a one-off report that compares YAMLRocks against PyYAML,
  ruamel.yaml, and yamlium. Run `uv run --group bench python bench/bench.py`, or
  add `--save` to refresh `bench/RESULTS.md`.
- `bench/test_benchmarks.py` measures YAMLRocks's _own_ operations through the
  [`pytest-codspeed`](https://github.com/CodSpeedHQ/pytest-codspeed) `benchmark`
  fixture. [CodSpeed](https://codspeed.io) runs these on every pull request under
  instrumentation and comments with any regression against the base branch.

```bash
uv run --group codspeed pytest bench --codspeed   # local walltime; CI instruments
```

These live under `bench/` (outside `testpaths`), so a normal `pytest` run does
not collect them. The CodSpeed CI job needs a `CODSPEED_TOKEN` repository secret.

## Fuzzing

`tests/robustness/test_fuzz.py` is a fast, always-on property check (random valid
structures and arbitrary bytes). For deeper, coverage-guided fuzzing of the Rust
parser, there are [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz) targets
under `fuzz/`:

| Target                   | What it drives                                                      | Contract                                       |
| ------------------------ | ------------------------------------------------------------------- | ---------------------------------------------- |
| `parse`                  | scanner → parser → composer (the round-trip AST)                    | never panic/hang                               |
| `decode`                 | fast `loads` path → `Value` tree → fast `dumps`, under both schemas | never panic/hang                               |
| `roundtrip`              | compose → emit → re-compose (the round-trip emitter)                | never panic/hang                               |
| `differential`           | `loads(dumps(loads(x)))` must equal `loads(x)`                      | never silently corrupt data                    |
| `differential_options`   | the same, under a matrix of non-default emit options                | never silently corrupt data                    |
| `roundtrip_differential` | compose → emit → `loads`, unmodified and with scalars modified      | never silently corrupt data                    |
| `reader_differential`    | the decoder and the round-trip composer read the same input         | accept and reject alike; read the same data    |
| `parser_differential`    | the pull parser and composer against the old pipeline and composer  | accept and reject alike; read the same events  |
| `decode_differential`    | the pull decoder behind `loads` against the old one, across options | accept and reject alike; build the same data   |
| `include`                | `!include`/`!include_dir_*`/`!secret`/`!env_var` over a temp tree   | never panic/hang; no read escapes the base dir |

```bash
cargo install cargo-fuzz             # once; needs a nightly toolchain
just fuzz 60                         # fuzz `parse` for 60s (the default target)
just fuzz 60 differential            # fuzz any target by name
cargo +nightly fuzz run parse        # or invoke cargo-fuzz directly, until a crash or Ctrl-C
```

A run starts from the inputs in its corpus directory (`fuzz/corpus/<target>/`,
not committed). Seeding it with the YAML test suite's inputs gives the fuzzer
every construct of the language to mutate from the first second:

```bash
mkdir -p fuzz/corpus/roundtrip_differential
find tests/data/yaml_test_suite/cases -name in.yaml -not -path '*/name/*' -not -path '*/tags/*' \
  | while read -r f; do cp "$f" "fuzz/corpus/roundtrip_differential/$(echo "$f" | tr / _)"; done
cargo +nightly fuzz run roundtrip_differential -- -fork=4 -ignore_crashes=1 -max_total_time=1200
```

The crash-only targets (`parse`, `decode`, `roundtrip`, `include`) check that no
input _crashes_ or hangs the engine. `differential` and `differential_options`
check something a crash-only target cannot: that `dumps` never emits YAML which
`loads` reads back as _different data_ (a mis-quoted string re-resolving to a
bool, a float losing precision). Such a bug produces wrong values, not a panic,
so only comparing the two trees surfaces it. `roundtrip_differential` holds the
round-trip emitter to the same standard: what an edited document's `to_yaml`
writes must load back as the data it was loaded from, document by document,
with every scalar replayed from its source, with one rebuilt from its value,
and with all of them rebuilt. `include` adds a security
assertion on top of never crashing: a resolved `!include` or `!secret` path can
never escape the configured base directory, so a traversal or a symlink swap is
caught as a confinement error rather than a read outside the tree.

`reader_differential` holds the two readers of the pull parser to each other.
The fast decoder behind `loads` and the round-trip composer behind
`OPT_ROUND_TRIP`, `OPT_ANNOTATED`, includes, secrets and env vars each read the
event stream on their own. Both must accept an input or both reject it, and when both accept,
every document must hold the same data. The stream-level rules both readers
enforce are shared (`src/parser/validate.rs`), so any disagreement is a
finding, with one exception: an alias bomb. The decoder expands aliases as it
reads and gives up past its node limit, while the composer keeps an alias as a
reference, so it accepts that document. The target also composes every input
under the decoder's data rules (`src/roundtrip/data_rules.rs`), the way an
annotated load does, with complex keys allowed and rejected. There the
exception goes: the composer must reject exactly what the decoder rejects, with
the same error kind, message and position.

`parser_differential` holds the pull parser (`src/parser/pull/`), the one
behind `loads`, to the old pipeline (the old parser, the shared stream rules
and the old fast decoder). Both must accept an input, or both reject
it with the same message at the same position, under the strict reading and
under PyYAML's lenient flow indentation, and the parser's events must be
well-formed. When both accept, they must read the same events: the parser's
events and the old parser's, read the way the decoder reads them, are both
written out in the YAML test suite's `test.event` format and must match line
for line (every node and its place, scalar styles and text, anchors, resolved
tags, aliases, and explicit document markers). Two exceptions, both listed in
`src/parser/pull/differential.rs`: the parser rejects constructs no YAML
allows and the decoder reads past (a block sequence entry without its `-`, a
flow entry without its `,`, a mapping key the scanner left without a mapping),
and the decoder's alias bomb limit is not compared. The same
comparison runs in the Rust tests over the YAML test suite (where every valid
case must also read as the events it lists) and the curated corpus, and, on
request, over the real-world corpus (`cargo test --lib -- --ignored
parser_corpus`, or any other folder of YAML files named in
`YAMLROCKS_PARSER_CORPUS`).

`parser_differential` also holds the round-trip composer, which reads the
pull parser, to the old composer, kept as the oracle on the old parser
(`src/roundtrip/composer/`). Every way the entry points compose must build the
same trees: every node with its spans, comments and layout details, the bytes
the emitter writes for the stream, each document's source slice, and the same
error under the decoder's data rules. The exceptions are the constructs the
pull parser rejects and where a complex key is reported (where the key
starts, as `loads` reports it). The Rust tests run it over the YAML test
suite, the curated corpus and the snapshots, and, on request, over the
real-world corpus too (`cargo test --release --lib -- --ignored
composer_corpus`, or any other folder named in `YAMLROCKS_COMPOSER_CORPUS`).

`decode_differential` holds the pull decoder (`src/decode/pull/`), the one
behind `loads` and `loads_all`, to the old decoder, kept as the oracle. Both must
accept an input and build the same documents (floats compared by their bits,
keys in order, merge keys resolved) and the same warnings, or reject it with the
same error kind, message and position. Each input runs under the default
options, under every option on, and under one combination of the full option
matrix picked by a hash of the input: the schema (1.2, 1.1, PyYAML's 1.1), the
duplicate-key error and warning, the complex-key check, timestamps, the
single-document rule and the 1.1 warning. The alias bomb limit is compared too.
The one exception is the pull parser's: the constructs it rejects and the old
decoder reads past. The Rust tests run every one of the 192 option combinations
over the YAML test suite and the curated corpus, and, on request, over the
real-world corpus (`cargo test --release --lib -- --ignored decode_corpus`, or
any other folder named in `YAMLROCKS_DECODE_CORPUS`) and over every file of a
fuzz corpus (`decode_fuzz_corpus`, with the folder in
`YAMLROCKS_DECODE_FUZZ_CORPUS`).

[ClusterFuzzLite](https://google.github.io/clusterfuzzlite/) builds every
target, fuzzes the ones a pull request's code change reaches for a few minutes,
and runs a longer batch every day (see
`.github/workflows/clusterfuzzlite.yaml` and `.clusterfuzzlite/`; the build
compiles every `fuzz/fuzz_targets/*.rs`, so a new target is picked up
automatically). A `parse`, `decode`, `roundtrip`, or `include` crash is an engine
bug (it may reject malformed input with an error, but must never panic or hang);
a `differential`, `differential_options`, or `roundtrip_differential` failure is
a correctness bug (a document that does not survive a `dumps`/`loads` or a
re-emit/`loads` round-trip), and a `reader_differential` failure is one too (the
same input reads differently depending on the load path). A
`parser_differential` failure is a bug in the pull parser or the composer, and a
`decode_differential` failure one in the pull decoder.

## Code quality

All checks are wired into [prek](https://prek.j178.dev) /
[pre-commit](https://pre-commit.com):

```bash
prek run --all-files
```

Or run the linters directly:

```bash
uv run ruff check . && uv run ruff format --check .  # Python lint + format
uv run mypy pysrc/yamlrocks                          # Python typing
uv run ty check pysrc/yamlrocks                      # Python typing (ty)
uv run codespell                                     # Spell check
uv run zizmor .github/workflows/ --persona=pedantic  # Actions security
cargo fmt --check                                    # Rust format
cargo clippy --all-targets -- -D warnings            # Rust lint
```

CI enforces all of the above; please make sure they pass before opening a pull
request.

### Dependency audits

Known-vulnerability and supply-chain checks run on a weekly schedule and whenever
a lockfile changes (see `.github/workflows/security-audit.yaml`). Run them locally
with:

```bash
just audit            # all three ecosystems at once
just audit-rust       # cargo audit (RustSec advisory database; needs cargo-audit)
just audit-python     # pip-audit over the locked dependencies (PyPI advisories)
just audit-docs       # npm audit signatures (registry signatures + provenance)
```

Integrity is already pinned by the lockfiles (`Cargo.lock`, `uv.lock`,
`docs/package-lock.json`) and the SHA-pinned actions; these audits add advisory
scanning on top.

## Conventions

- Match the style of the surrounding code; the codebase favors small, well-named
  functions and explicit error handling.
- Add tests for new behavior. Round-trip changes should preserve byte-for-byte
  fidelity for unmodified documents.
- Update the documentation under `docs/` when adding or changing user-facing
  features.
- There is no changelog to edit: release notes are drafted automatically by
  [Release Drafter](https://github.com/release-drafter/release-drafter) from
  merged pull requests, grouped by label. Give your pull request a clear,
  descriptive title (it becomes the release-note line) and the right label.

## Architecture

See the [architecture decision records](adr/) for the major design choices and
[`docs/`](docs/) for user-facing documentation.
