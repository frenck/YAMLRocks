# ADR-022: One pull parser for every reader

**Date**: 2026-12-03
**Status**: Accepted

**Context**: [ADR-001](001-build-a-custom-yaml-parser-instead-of-using-saphyr-parser.md)
gave us our own parser, and [ADR-004](004-single-parser-with-dual-resolver-for-yaml-1-1-1-2.md)
promised one parser for both YAML versions. In practice the grammar ended up
living twice. The parser turned the whole token stream into a flat list of
loosely shaped events, and each reader made sense of that list on its own: the
fast decoder behind `loads` checked where keys, values and entries could go,
and the round-trip composer behind `OPT_ROUND_TRIP`, `OPT_ANNOTATED`, includes
and `upgrade()` checked it again, its own way. A shared module of stream rules
(`validate.rs`) kept the two in step where it could, and a differential fuzz
target caught the rest after the fact. The November 2026 audit named this the
root finding: there was no real parser, and every grammar fix had to land
twice and agree.

It showed. The two readers read past different invalid input (`{a: b c: d}`
loaded as `{'a': 'b c', None: 'd'}`), so `loads(x)` and
`loads(x, option=OPT_ANNOTATED)` could disagree. The composer held the parser's
whole event list in memory before building a node.

**Options considered**:

1. Keep both readers and harden the differential between them
2. Move the grammar into the parser, as a pull parser every reader drives
3. Replace the parser with an external one

**Decision**: Option 2. One pull parser (`src/parser/`) owns the grammar and
the stream rules. It is a state machine over the scanner with an explicit
state stack, so it never recurses per nesting level, and it hands out one
well-formed event at a time: every collection it opens it closes, keys and
values alternate, an empty node is an empty plain scalar, and a node's anchor,
tag and indicators (`?`, `-`) travel on its own event. The fast decoder
(`src/decode/decoder.rs`) and the composer (`src/roundtrip/composer.rs`) both
pull from it and only build: a `Value` tree, or a `YamlNode` tree. What stays
with a reader is what needs its own state: unknown aliases, the alias
expansion budget, duplicate and complex keys.

It landed in steps, each proven against the old code before anything depended
on it: the parser next to the old one (B1, #692), a decoder on it (B2, B3,
#693, #698), `loads` switched (B4, #701), the details the composer reads
(B5a, #702), the composer switched (B5b, #703), and the old parser, both
old readers and the differential oracles removed (B6).

**Rationale**:

- **One grammar**: a fix lands once. Every load path accepts and rejects the
  same input with the same message at the same position, by construction
  instead of by test.
- **Stricter where YAML is**: invalid input the old readers read past (a flow
  entry without its `,`, a block sequence entry without its `-`, a key marker
  with no mapping) is now rejected on every path. PyYAML rejects all of it too.
- **No behaviour drift**: errors keep the messages and positions they had,
  including which error wins when the scanner fails further on (the parser
  scans ahead on the error path only). The YAML test suite's 94 invalid cases
  are pinned with message, line and column in
  `tests/compliance/yaml_test_suite_errors.txt`, through `loads`, round-trip
  and annotated loads.
- **Speed**: pulling events avoids the event list. With the parser's lookahead
  kept in place and an 80-byte event (B3), the pull decoder ran at 0.63 to
  0.97x the old decoder's time across the measured workloads. Switching `loads`
  (B4) took 5% off wall time on 400 real-world files, 29% on a 600 KB flow
  document and 3.5% on 20k tiny documents. Switching the composer (B5b) took
  0.4 to 2.7% off round-trip instructions per load and 13 to 18% off wall time
  on a large block document.

**Consequences**:

- The parser is the one place to change the grammar, and its tests carry what
  the differentials used to: the YAML test suite's `test.event` streams for
  every valid case, the pinned errors for every invalid one, and written-out
  expectations for the decoder and the composed trees.
- The `parser_differential` fuzz target became `events`: well-formed events
  under the strict and the lenient (PyYAML) reading, and the decoder agreeing
  with them. `decode_differential` went with the old decoder; with one grammar
  there is nothing independent left to compare. `reader_differential` stays,
  holding the decoder and the composer to the same data.
- Per-event glue between the parser and the decoder costs 3.5 to 7.9% more
  decode instructions on some inputs than the old decoder walking its list,
  while the wall time is lower everywhere. It is the first place to look for
  more speed.
- Open follow-ups:
  - Events carry where a node starts, not where it ends; the composer
    recounts end positions, which bounds a long single-line flow document.
  - Nodes the source leaves out (a missing value, an empty key) keep the
    zero-width positions the old composer gave them, because comment
    attachment, `locate()` and `__line__` read them. Giving them real spans is
    a separate change.
  - A flow collection used as the key of a flow sequence pair (`[[a]: b]`) is
    the one shape the scanner does not mark as a key; the parser follows the
    key with a `RetroactivePair` marker until the scanner does.
