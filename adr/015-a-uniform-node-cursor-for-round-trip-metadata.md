# ADR-015: A uniform `YAMLRocksNode` cursor for round-trip metadata

**Date**: 2026-06-08
**Status**: Accepted; builds on ADR-011 (comment attachment)

**Context**: Round-trip mode preserves comments, source locations, scalar/
collection styles, anchors, and tags, but item access had no way to _expose_
them at a leaf. `doc["server"]["port"]` resolves to the plain integer `8080`,
and a bare `int`/`str`/`bool`/`None` has nowhere to carry a comment or a line
number. The same gap applies uniformly to line, column, file, style, anchor,
and tag.

**Options considered**:

1. **Rich scalar subclasses** - return an `int`/`str` subclass carrying
   `.comment`, `.line`, etc.
2. **A `.__node__` accessor on returned values** - hang a handle off the value.
3. **A parallel `YAMLRocksNode` cursor** reached via `doc.node[...]`, where indexing a
   `YAMLRocksNode` always returns another `YAMLRocksNode`.

**Decision**: Option 3, a `YAMLRocksNode` handle, `{ root: Py<YAMLRocksDocument>, path }`, with
`YAMLRocksDocument.node` (and `YAMLRocksDocumentView.node`) as the root cursor.

**Rationale**:

- **Python finality kills the rich-scalar approach.** `bool` and `NoneType` are
  not subclassable, subclass metadata evaporates across arithmetic/operations,
  and an immutable, detached scalar cannot write back to the AST. So Option 1
  cannot be uniform or write-through.
- **Item access should stay value-shaped.** Most code wants the plain value;
  making every leaf a wrapper (Options 1/2) would tax the common path and
  surprise users. A _separate_ cursor keeps `doc[...]` cheap and adds metadata
  only where asked.
- **A path-addressed handle composes with the existing model.** `YAMLRocksNode` reuses
  `resolve_path`/`child_ref` and the anchor map, so it never holds a
  reference into the tree and resolves aliases the same way views do. Each
  step names the node it was made from, not only where it was: a mapping
  value by its key node, a sequence item by its identity. So a handle
  follows its item when an earlier one is deleted, and stays on it when it
  is assigned. When the node it names is gone (its key deleted or rewritten,
  its item deleted), the handle is stale and raises `KeyError`, instead of
  quietly reading whatever took that place.
- **Comment placement matches YAML.** `comment` is the value's inline comment;
  `comment_before` is the standalone comment above the node. For a mapping pair
  the "before" comment belongs to the key, except the first key of a mapping,
  whose leading comment the composer (ADR-011) stores on the enclosing mapping -
  `resolve_head` targets whichever node actually holds it so reads, writes, and
  emission agree.

**Surface**: `value` (get/set, write-through, preserves comments/anchor/tag),
`comment`/`comment_before` (get/set bare text, `None` clears), `line`/`column`
(1-based), `file`, `style` (`plain`/`single`/`double`/`literal`/`folded` for
scalars, `block`/`flow` for collections), `anchor`, `tag`, and `YAMLRocksNode`-returning
indexing.

**Consequences**:

- `comment_after` (foot) was deliberately **not** exposed: the emitter only
  renders foot comments at the document root, so a per-node setter would
  silently no-op, worse DX than omitting it. Foot comments still round-trip at
  the document level as before.
- Surfacing `style` revealed that the composer discarded the flow/block flag, so
  an _edited_ document re-emitted flow collections (`[a, b]`) as block. Fixed by
  threading the `flow` flag from `MappingStart`/`SequenceStart` into
  `NodeStyle`; flow layout now survives a re-emit, not just an untouched
  document.

_Update (2026-12-21):_ `comment_after` is exposed now, as a getter and a setter
on `YAMLRocksNode`. The emitter renders a foot comment after a block mapping or
block sequence that has entries and is written in the file itself, and at the
document root, so the setter takes one there. Below the root it raises
`ValueError` on anything else: a scalar, a flow or empty collection, or a node
an include directive brought in. Clearing it with `None` always works.

_Update (2026-12-31):_ a mapping key has a cursor too. `node.key` stands on the key
of the entry, which gives it a position, a tag and a style of its own, and setting
its `value` renames the key in place. A key the mapping has already is refused, as
`insert()` refuses it. Indexing reaches one entry per key, so it is not a way to
see every key: a repeated one is only reached at its last entry. That walk is
`to_tree()`, whose nodes carry the same positions. A separate walk method, and a
public token stream, were left out: `to_tree()` visits every key already.

_Update (2026-12-31), character offsets:_ `offset` and `end_offset` count bytes, and
those do not index a Python `str` with other characters than ASCII. `char_offset`
and `end_char_offset` do. They are properties of their own, so the meaning of the
byte offsets does not depend on how the source was given, and `to_tree()` nodes
have them too. An index of the characters is built per text, when the first one is
asked for, so a load and `to_tree()` do not pay for it. A snapshot therefore keeps
the source text alive, and a document of `loads_all()` that of its whole stream.
The annotated types have byte offsets only: they do not hold the source, and
slicing the encoded text gives the same result.
