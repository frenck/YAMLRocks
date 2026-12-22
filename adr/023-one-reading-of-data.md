# ADR-023: One reading of data

**Date**: 2026-12-14
**Status**: Accepted

**Context**: [ADR-022](022-one-pull-parser-for-every-reader.md) gave every load
path one grammar, so they all accept and reject the same input. What a valid
document _means_ as Python data was still decided in several places. Following
up on the November 2026 audit, we counted four walkers from a tree to Python
objects, four implementations of the `<<` merge, and seven definitions of when
two mapping keys are the same key.

They had drifted. `OPT_TIMESTAMPS` did nothing on annotated and include loads. A
tag handler on a merge source ran after the merge on `loads` and before it on
annotated loads. A handled tag in a collection key was dropped on some paths,
which could turn two keys into one and lose a value. `walk()` applied no merges,
and a schema checked values the loaded data did not have. A user who added
`OPT_ANNOTATED` for line numbers could get different data.

**Options considered**:

1. Keep the implementations apart and hold them together with tests
2. Read everything through one tree and one walker, plain `loads` included
3. Share the rules, and keep a separate walker only where speed needs one

**Decision**: Option 3. A document has one meaning as data, whichever way it is
loaded, and each rule behind that meaning lives in one place:

- **Key identity**: `ScalarKey` (`src/scalar_key.rs`) says when two scalar keys
  are one key. It follows the Python `dict` the mapping becomes. The
  duplicate-key checks, the merges over a tree and the key lookups on a
  round-trip document all use it. A merge that builds a `dict` lets that `dict`
  compare the keys. Keys under a tag that a handler resolves are the exception:
  they compare by type and value as written, before the handler runs. `!t [1]`
  and `!t [1.0]` are no duplicates, even when the handler makes equal keys of
  them.
- **Merges**: `src/merge_plan/` holds the `<<` rules. `Merge` builds a merged
  mapping, for loads and for schema validation. `ranked_entries` answers the
  same question for a view of a document without copying anything. A test holds
  the two to each other.
- **The walk to Python**: `NodeReader` (`src/roundtrip/read.rs`) is the only walk
  from the round-trip tree to Python objects. `to_dict()`, the views, `walk()`,
  annotated loads and include, secret and env-var loads all read through it.
  What it builds for each node is up to its sink: plain or annotated objects.
- **The fast path** keeps its own tree and walker for plain `loads`. It shares
  the parser, key identity and merge rules, and is the reference the other paths
  are tested against.

Two nets hold the paths together. `tests/core/test_data_paths_agree.py` loads a
list of known difficult shapes and the YAML test suite through every path, under
twelve option sets. The `load_paths` fuzz target runs the real Python loads
against each other on any input.

It landed in steps: the test net (#729), key identity (#730), the merge plan
(#733), the walker (#736) and its merges (#743), the views (#744, #745),
`walk()` (#747), tag handlers in keys (#748), timestamps (#749), schema
validation (#751) and the fuzz target (#754).

**Rationale**:

- **A fix lands once**: a change to a rule reaches every path that uses it.
  Option 1 would still need every fix in several places.
- **Speed decides the one exception**: plain `loads` builds a lighter tree
  without positions, styles or comments. Reading it through the round-trip tree
  would make the most used path pay for what it throws away.
- **Options add, they do not change**: `OPT_ANNOTATED` adds positions and
  `OPT_SECRETS` resolves secrets. Neither changes how the rest of the document
  reads.

**Consequences**:

- A new rule about data goes into the shared module, never into one path. A new
  way to load joins both nets.
- Several fixes were breaking, as a path that differed had to change. The largest
  is that what a tag handler returns for a `<<` source now merges on every path.
- **Alias bombs have one limit and two ways to count.** Every path holds a
  document to the same ten million nodes (`MAX_NODES`) and raises the same error.
  Plain `loads` gives each alias an object of its own, so it counts everything
  an alias repeats, and annotated loads and schema validation refuse the same
  documents. A round-trip read, and a load with includes, secrets or environment
  variables, shares one object per anchor, so it counts only what it does copy:
  merges and collection keys. Those paths can therefore take a document that
  `loads` refuses, unless the load also sets `OPT_ANNOTATED` or
  `OPT_REJECT_COMPLEX_KEYS`: then it counts as `loads` does. We looked at counting
  the same way everywhere and left it out: it would either refuse documents that
  load today or need plain `loads` to share alias objects.
- Known differences that remain:
  - Plain `loads` copies an aliased collection, where the other paths return one
    shared object. Sharing it would let a change to one show up in the other, so
    it is a decision of its own.
  - A round-trip document ignores tag handlers and `OPT_REJECT_COMPLEX_KEYS`, and
    leaves out the empty documents of a stream.
  - A secret that `secrets.yaml` defines through a merge is not found.
  - With `OPT_PASSTHROUGH_TAG`, two equal tagged keys can be one entry or two,
    depending on the path. Merged `.nan` keys have the same problem.
  - With `OPT_DUPLICATE_KEYS_ERROR`, every path rejects a repeated key, but the
    reported position can differ.

_Update (2026-12-21):_ One of the known differences changed. A round-trip load
now refuses a tag handler and `OPT_REJECT_COMPLEX_KEYS` instead of ignoring them:
`loads(..., tag_handler=..., option=OPT_ROUND_TRIP)` raises `TypeError` (so does
`tags=`), and `OPT_ROUND_TRIP | OPT_REJECT_COMPLEX_KEYS` raises
`YAMLRocksOptionError`. A round-trip document still leaves out the empty
documents of a stream.
