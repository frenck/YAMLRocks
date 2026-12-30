# ADR-024: Assigning a parsed node writes a copy

**Date**: 2026-12-30
**Status**: Accepted

**Context**: `doc["new"] = doc["script"]` raised `TypeError`. A view, a cursor,
and a document are live handles, not data, so only `to_dict()` or `.value` could
be assigned, and that drops every comment, quote, tag, and number text. Moving a
block to another key, or wrapping it in a new one, is an ordinary edit of a
configuration file, and it could not be done without losing how the block was
written.

**Options considered**:

1. Keep raising, and offer a separate `copy()` or `move()`.
2. Move the node: the handle and the document share it afterwards.
3. Write an independent copy.

**Decision**: Option 3. Every way of writing a value takes a view, a cursor, or a
document, also inside a plain list or dict, and writes a copy of the node:

- **The copy is independent.** The original stays until it is deleted, and an
  edit to one does not change the other. A move is a copy and a `del`.
- **Aliases keep their meaning.** An alias stays `*name` where the last definition
  of that name above it is the same one. Everywhere else, also in another
  document, its value is written out. An anchor inside the copied part is dropped,
  and aliases to it in the copy are written out, as `detach()` does.
- **Directives stay directives, or the assignment raises.** An `!include`,
  `!secret`, or `!env_var` is copied as it is where it surely reads the same
  thing. Anywhere else the assignment raises and names the directive. Nothing is
  written out, so a secret never lands in a file as plain text.
- **Comments inside the copy come along.** To a new key, so do the one above the
  key and the one behind it. A key that exists keeps its own, and the ones around
  the source stay behind, as for a plain value.

**Rationale**:

- **It is what the statement says.** `a[k] = b[j]` works on every Python
  container, and there was nothing else it could mean here.
- **A shared node is a trap.** In a dict two keys can hold one list. In a file the
  text is there twice, so an edit that shows up in both would have no text to
  explain it.
- **A copy that reads differently is worse than an error.** The rules for aliases
  and directives come down to one check: does this mean the same at the new
  place. What can be written out safely is, and the rest is refused.

**Consequences**:

- `detach()` still writes an `!include` out in full, where an assignment keeps
  the directive. `detach()` is asked for a value of its own; a copy is asked for
  the same thing again.
- A copy is charged to the same node budget as aliases (`MAX_ALIAS_NODES`), per
  assignment, and to the nesting limit. `doc["a"]["b"] = doc["a"]` in a loop
  doubles the document each time, and ends in an error.
- A copied include is one more use of its file. When two uses are edited
  differently, `save()` refuses, as it does for two includes that were loaded.
- A part of what a `!secret` holds cannot be copied out of its `secrets.yaml`.
- A mapping key stays plain data: a view or cursor as a key raises `TypeError`.
