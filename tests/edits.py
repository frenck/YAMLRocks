"""Helpers that check what one edit does to the rest of a round-trip document.

Changing one thing in a document should change that thing and nothing else.
Each edit here is made to one scalar of a document, and the output is compared
with the source: the edited entry may change, everything around it has to be
there still, byte for byte.

The scalar is picked the same way every time, from the middle of the document
on, so a file always gets the same edits and a failure can be reproduced.
"""

from __future__ import annotations

import dataclasses
import itertools
import re
from collections.abc import Callable, Iterator
from typing import Any

import reemit
import yamlrocks

#: What the edits write. The value is an int in every schema and the texts are
#: plain, so nothing about quoting gets in the way.
NEW_VALUE = 424242
NEW_KEY = "added_by_edit"
NEW_COMMENT = "written by edit"
NEW_ANCHOR = "set_by_edit"

#: How many scalars or entries an edit may try before the document counts as
#: having no place for it.
MAX_ATTEMPTS = 25

#: The anchor and tag a value can have in front of it on its line.
PROPERTIES = rb"(?:[&!][^\s]*[ \t]+)*"

#: What stands before a value that shares its line with its key or its dash,
#: and with nothing else.
MAPPING_ENTRY = re.compile(
    rb"(?P<indent> *)(?![ \-?#\[{])[^\n]*?:[ \t]+" + PROPERTIES + rb"\Z"
)
SEQUENCE_ENTRY = re.compile(rb"(?P<indent> *)-[ \t]+" + PROPERTIES + rb"\Z")

#: What may follow such a value on its line.
REST_OF_LINE = re.compile(rb"[ \t]*(?:[ \t]#[^\r\n]*)?(?:\r\n?|\n|\Z)")

#: The line break a text ends with, if any.
LINE_BREAK = re.compile(rb"(?:\r\n?|\n)?\Z")

#: A line break: YAML ends a line with `\r\n`, a lone `\r`, or `\n`.
ANY_LINE_BREAK = re.compile(rb"\r\n|\r|\n")

#: The header of a keep-chomped block scalar.
KEEPS_LINE_BREAKS = re.compile(rb"[|>]\d?\+")


#: A line that holds no data: blank, or only a comment.
TRIVIA_LINE = re.compile(rb"[ \t]*(?:#[^\r\n]*)?(?:\r\n?|\n)?\Z")

Document = yamlrocks.YAMLRocksDocument


@dataclasses.dataclass(frozen=True)
class Scalar:
    """One scalar of a document: its path, and the bytes of its own text."""

    path: tuple[Any, ...]
    start: int
    end: int


@dataclasses.dataclass(frozen=True)
class Entry:
    """A block entry on one line: its scalar, and that line in the source."""

    scalar: Scalar
    line_start: int
    line_end: int
    indent: bytes
    in_mapping: bool
    siblings: int
    anchor: str | None


@dataclasses.dataclass(frozen=True)
class Places:
    """Where a document can be edited: its first scalars and entries to try."""

    scalars: list[Scalar]
    entries: list[Entry]


def load(source: bytes) -> Document:
    """`source` as a round-trip document."""
    doc = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)
    assert isinstance(doc, Document)
    return doc


def node_at(doc: Document, path: tuple[Any, ...]) -> yamlrocks.YAMLRocksNode:
    """The node of `doc` at `path`."""
    node = doc.node
    for key in path:
        node = node[key]
    return node


def container_at(doc: Document, path: tuple[Any, ...]) -> Any:
    """The mapping or sequence of `doc` at `path`, to add to or delete from.

    A stream is a list of its documents, so a path starts in the first one.
    """
    single = repr(doc) == "YAMLRocksDocument(documents=1)"
    container: Any = doc if single else doc[0]
    for key in path:
        container = container[key]
    return container


def scalars(source: bytes, doc: Document) -> Iterator[Scalar]:
    """The scalars of `doc` that can be edited, from the middle one on.

    In a stream that is its first document, the one `doc.node` addresses. A
    scalar read through an alias or a merge key is left out: it is written
    elsewhere, so an edit there is another kind of edit.
    """
    paths = [path for path, _ in doc.walk() if path]
    middle = len(paths) // 2
    for path in itertools.chain(paths[middle:], paths[:middle]):
        node = doc.node
        try:
            for key in path:
                node = node[key]
                if node.is_alias:
                    break
        except (KeyError, IndexError, ValueError):
            continue
        if node.is_alias or node.style in ("block", "flow"):
            continue

        start, end = node.offset, node.end_offset
        # A block scalar's range holds the line break that ends its last line
        # and the blank lines below it, and can run on into the indentation of
        # the line after those. Only under keep chomping (`|+`) are the blank
        # lines part of its value. Without a line break, spaces at the end are
        # part of its text.
        if source[start : start + 1] in (b"|", b">"):
            through_line_break = source[start:end].rstrip(b" ")
            line_break = LINE_BREAK.search(through_line_break)[0]
            if line_break and KEEPS_LINE_BREAKS.match(through_line_break):
                end = start + len(through_line_break) - len(line_break)
            elif line_break:
                end = start + len(through_line_break.rstrip(b" \r\n"))
                end += len(re.match(rb" *", source[end:])[0])

        # A value a merge key brings in sits outside the mapping it shows up in.
        holder = node_at(doc, path[:-1])
        if end > start and holder.offset <= start < holder.end_offset:
            yield Scalar(path, start, end)


def entries(source: bytes, doc: Document) -> Iterator[Entry]:
    """The scalars of `doc` that are block entries on a line of their own."""
    for scalar in scalars(source, doc):
        line_start = 1 + max(
            source.rfind(b"\n", 0, scalar.start), source.rfind(b"\r", 0, scalar.start)
        )
        rest = REST_OF_LINE.match(source, scalar.end)
        if rest is None or len(lines_of(source[scalar.start : scalar.end])) > 1:
            continue

        # A flow collection can put its entries on lines of their own too.
        parent = scalar.path[:-1]
        holder = node_at(doc, parent)
        if holder.style != "block":
            continue

        # Not by the path: an integer there can be a key as well as a position.
        before_value = source[line_start : scalar.start]
        mapping_entry = MAPPING_ENTRY.match(before_value)
        opening = mapping_entry or SEQUENCE_ENTRY.match(before_value)
        if opening is None:
            continue

        # In another column than the collection it is read from, the entry is
        # one of a mapping written under a merge key (`<<:`) there.
        if len(opening["indent"]) != holder.column - 1:
            continue

        yield Entry(
            scalar=scalar,
            line_start=line_start,
            line_end=rest.end(),
            indent=opening["indent"],
            in_mapping=mapping_entry is not None,
            siblings=len(container_at(doc, parent)),
            anchor=node_at(doc, scalar.path).anchor,
        )


def find_places(source: bytes) -> Places:
    """The places to edit `source`, at most `MAX_ATTEMPTS` of each kind."""
    doc = load(source)
    return Places(
        scalars=list(itertools.islice(scalars(source, doc), MAX_ATTEMPTS)),
        entries=list(itertools.islice(entries(source, doc), MAX_ATTEMPTS)),
    )


# -- What an edit may change ---------------------------------------------------


def only_entry_removed(source: bytes, output: bytes, entry: Entry) -> bool:
    """Whether only the line of `entry` went, with comment and blank lines next to it.

    Which of those lines belong to the entry is for the tests that spell out
    their output to say.
    """
    before, after = lines_of(source), lines_of(output)
    gone = len(before) - len(after)
    line = line_of(source, entry)

    # A source that ends without a line break is written without one. When its
    # last line goes, the line that is last now gives up its own. The line of
    # the entry says whether it did: the text of the lines can be the same.
    ends_without_break = not LINE_BREAK.search(before[-1])[0]
    if ends_without_break and after and line >= len(after):
        was = before[len(after) - 1]
        if was != after[-1] and was.rstrip(b"\r\n") == after[-1]:
            after[-1] = was

    # The lines that went are next to each other, the entry's among them.
    for first in range(max(0, line - gone + 1), line + 1):
        if after == before[:first] + before[first + gone :]:
            others = before[first:line] + before[line + 1 : first + gone]
            return all(TRIVIA_LINE.match(other) for other in others)
    return False


def only_key_added(source: bytes, output: bytes, entry: Entry) -> bool:
    """Whether the new key is one new line, below `entry` and in its column."""
    before, after = lines_of(source), lines_of(output)
    ending = LINE_BREAK.search(before[0])[0] or b"\n"
    added = entry.indent + f"{NEW_KEY}: {NEW_VALUE}".encode()
    position = next(
        (at for at, line in enumerate(after) if line.rstrip(b"\r\n") == added), 0
    )
    if position <= line_of(source, entry):
        return False

    # A last line without a line break gets one when the key comes below it.
    # The key is the last line then, and may go without one itself.
    allowed = [added + ending]
    if position == len(before) and not LINE_BREAK.search(before[-1])[0]:
        before[-1] += ending
        allowed.append(added)
    return (
        after[position] in allowed
        and after[:position] + after[position + 1 :] == before
    )


def only_comment_set(source: bytes, output: bytes, entry: Entry) -> bool:
    """Whether only what follows the value of `entry` on its line changed."""
    above = source[: entry.scalar.end]
    below = source[entry.line_end :]
    ending = LINE_BREAK.search(source[entry.line_start : entry.line_end])[0]

    # A last line without a line break may get one.
    written = rb"[ \t]+# " + NEW_COMMENT.encode() + (ending or rb"\n?")
    return (
        output.startswith(above)
        and output.endswith(below)
        and re.fullmatch(written, output[len(above) : len(output) - len(below)])
        is not None
    )


def only_anchor_set(source: bytes, output: bytes, entry: Entry) -> bool:
    """Whether only the anchor in front of the value of `entry` changed.

    The new one takes the place of the old one, or goes right in front of the
    value, behind its tag.
    """
    line = source[entry.line_start : entry.scalar.start]
    new = f"&{NEW_ANCHOR}".encode()
    if entry.anchor is None:
        written = line + new + b" "
    else:
        anchor = anchor_of_value(line, entry.anchor)
        if anchor is None:
            return False
        written = line[: anchor.start("name")] + new + line[anchor.end("name") :]
    return output == source[: entry.line_start] + written + source[entry.scalar.start :]


def only_anchor_cleared(source: bytes, output: bytes, entry: Entry) -> bool:
    """Whether only the anchor in front of the value of `entry` went, with its blanks."""
    line = source[entry.line_start : entry.scalar.start]
    anchor = entry.anchor and anchor_of_value(line, entry.anchor)
    if not anchor:
        return False
    written = line[: anchor.start()] + line[anchor.end() :]
    return output == source[: entry.line_start] + written + source[entry.scalar.start :]


def anchor_of_value(line: bytes, name: str) -> re.Match[bytes] | None:
    """The anchor `name` of the value `line` leads up to, with the blanks behind it.

    The last one on the line: the properties of the value stand right in front
    of it, and a key before them can hold the same text (`"&x ": &x 1`). The
    `name` group is the anchor alone.
    """
    anchor = re.compile(
        rb"(?<![^ \t])(?P<name>&" + re.escape(name.encode()) + rb")[ \t]+"
    )
    found = list(anchor.finditer(line))
    return found[-1] if found else None


def first_line_break(text: bytes) -> bytes:
    """The line break `text` ends its first line with, `\\n` without one."""
    found = ANY_LINE_BREAK.search(text)
    return found[0] if found else b"\n"


def line_breaks_in(text: bytes) -> set[bytes]:
    """The kinds of line break `text` ends its lines with."""
    return set(ANY_LINE_BREAK.findall(text))


def line_of(source: bytes, entry: Entry) -> int:
    """The index of the line `entry` is on."""
    return len(lines_of(source[: entry.line_start]))


def lines_of(source: bytes) -> list[bytes]:
    """The lines of `source`, each with its line break: every kind YAML has.

    Not `bytes.splitlines`, which also splits on characters that end no line
    in YAML.
    """
    return re.findall(rb"[^\r\n]*(?:\r\n?|\n)|[^\r\n]+", source)


# -- The edits -----------------------------------------------------------------


def replace_value(source: bytes, places: Places) -> bool | None:
    """Give one scalar a new value; only the bytes of the old value may go."""
    for scalar in places.scalars:
        doc = load(source)
        try:
            node_at(doc, scalar.path).value = NEW_VALUE
        except ValueError:
            continue

        # A comment behind a block scalar's indicator (`key: | # note`) sits
        # within its range, but is no part of its value.
        old = source[scalar.start : scalar.end]
        header = re.match(rb"[|>][^\s]*([ \t]+#[^\r\n]*)", old)
        new = str(NEW_VALUE).encode() + (header[1] if header else b"")
        expected = source[: scalar.start] + new + source[scalar.end :]

        output = doc.to_yaml()
        if output != expected:
            assert reemit.data_of(output) == reemit.data_of(expected), (
                f"replacing {scalar.path} changed other data too"
            )
        return output == expected
    return None


def delete_entry(source: bytes, places: Places) -> bool | None:
    """Delete one entry; see :func:`only_entry_removed`."""

    def delete(doc: Document, entry: Entry) -> None:
        del container_at(doc, entry.scalar.path[:-1])[entry.scalar.path[-1]]

    # A duplicated key goes everywhere it is written, not on one line only.
    try:
        yamlrocks.loads_all(source, option=yamlrocks.OPT_DUPLICATE_KEYS_ERROR)
    except yamlrocks.YAMLRocksDecodeError:
        return None

    # Deleting the only entry leaves an empty collection to write.
    candidates = [entry for entry in places.entries if entry.siblings > 1]
    return edit_entry(source, delete, only_entry_removed, candidates)


def add_key(source: bytes, places: Places) -> bool | None:
    """Add a key to one mapping; see :func:`only_key_added`."""

    def add(doc: Document, entry: Entry) -> None:
        container_at(doc, entry.scalar.path[:-1])[NEW_KEY] = NEW_VALUE

    candidates = [entry for entry in places.entries if entry.in_mapping]
    return edit_entry(source, add, only_key_added, candidates)


def only_comment_above_set(
    source: bytes, output: bytes, entry: Entry, loaded: str | None
) -> bool:
    """Whether the comment lines `entry` was loaded with, `loaded`, changed into one.

    Blank lines between those comment lines may go with them.
    """
    before, after = lines_of(source), lines_of(output)
    line = line_of(source, entry)
    indent = entry.indent
    # The first key of an item with its dash on a line of its own shares its
    # comment lines with that item: they go above the dash.
    dash = re.match(rb"([ ]*)-[ \t]*(?:\r\n|\n|\r)", before[line - 1]) if line else None
    if dash:
        line -= 1
        indent = dash[1]
    ending = LINE_BREAK.search(before[line])[0] or first_line_break(source)
    written = indent + f"# {NEW_COMMENT}".encode() + ending

    # It takes the place of the comment lines the entry was loaded with,
    # the last ones of the run of comment and blank lines right above it,
    # or goes below the run's comment lines when it had none. Comment lines
    # of another node above them stay, and only blank lines go with them.
    top = line
    while top > 0 and TRIVIA_LINE.match(before[top - 1]):
        top -= 1
    comments = [at for at in range(top, line) if before[at].strip()]
    own = len(loaded.split("\n")) if loaded is not None else 0
    if own > len(comments):
        return False
    others, own_lines = comments[: len(comments) - own], comments[len(comments) - own :]
    after_others = others[-1] + 1 if others else top
    firsts = range(after_others, (own_lines[0] if own_lines else line) + 1)
    lasts = range(own_lines[-1] + 1 if own_lines else after_others, line + 1)

    # `after` must be `before[:first]`, the written line, then
    # `before[last:]`. The lines both share at the start and at the end
    # settle that for every `first` at once, so a long run of blank lines
    # costs one pass instead of one comparison per pair.
    shared_start = 0
    for old_line, new_line in zip(before, after, strict=False):
        if old_line != new_line:
            break
        shared_start += 1
    shared_end = 0
    for old_line, new_line in zip(reversed(before), reversed(after), strict=False):
        if old_line != new_line:
            break
        shared_end += 1

    for first in firsts:
        kept_below = len(after) - first - 1
        last = len(before) - kept_below
        if (
            last in lasts
            and first <= last
            and first <= shared_start
            and kept_below <= shared_end
            and after[first] == written
        ):
            return True
    return False


def set_comment_above(source: bytes, places: Places) -> bool | None:
    """Set the comment lines above one entry; see :func:`only_comment_above_set`."""

    # Kept from the edit, as loading the source again for it would hold two
    # documents at once, too much for the largest files.
    loaded: list[str | None] = []

    def comment(doc: Document, entry: Entry) -> None:
        node = node_at(doc, entry.scalar.path)
        loaded.append(node.comment_before)
        node.comment_before = NEW_COMMENT

    def is_local(source: bytes, output: bytes, entry: Entry) -> bool:
        return only_comment_above_set(source, output, entry, loaded[-1])

    return edit_entry(source, comment, is_local, places.entries)


def set_comment(source: bytes, places: Places) -> bool | None:
    """Set the comment behind one value; see :func:`only_comment_set`."""

    def comment(doc: Document, entry: Entry) -> None:
        node_at(doc, entry.scalar.path).comment = NEW_COMMENT

    return edit_entry(source, comment, only_comment_set, places.entries)


def set_anchor(source: bytes, places: Places) -> bool | None:
    """Set the anchor of one value; see :func:`only_anchor_set`."""

    def anchor(doc: Document, entry: Entry) -> None:
        node_at(doc, entry.scalar.path).anchor = NEW_ANCHOR

    return edit_entry(source, anchor, only_anchor_set, places.entries)


def clear_anchor(source: bytes, places: Places) -> bool | None:
    """Take the anchor of one value away; see :func:`only_anchor_cleared`."""

    def clear(doc: Document, entry: Entry) -> None:
        node_at(doc, entry.scalar.path).anchor = None

    # Only those with one: loading a big file for every entry without an
    # anchor costs more time and memory than the whole check.
    anchored = [entry for entry in places.entries if entry.anchor is not None]
    return edit_entry(source, clear, only_anchor_cleared, anchored)


def edit_entry(
    source: bytes,
    edit: Callable[[Document, Entry], None],
    is_local: Callable[[bytes, bytes, Entry], bool],
    candidates: list[Entry],
) -> bool | None:
    """Make `edit` to the first of `candidates` that does not refuse it.

    An edit that would break an alias is refused, which is no concern here.
    """
    for entry in candidates:
        doc = load(source)
        try:
            edit(doc, entry)
        except ValueError:
            continue

        # What the edit means is settled by rendering the whole tree, so a
        # piece of source copied in the wrong place cannot go unnoticed.
        output = doc.to_yaml()
        from_tree = reemit.emit_from_tree(doc)
        if output != from_tree:
            assert reemit.data_of(output) == reemit.data_of(from_tree), (
                f"the edit at {entry.scalar.path} changed other data too"
            )

        # A source that ends its lines one way is written back that way,
        # also where the edit rebuilds it.
        line_breaks = line_breaks_in(source)
        if len(line_breaks) == 1:
            assert line_breaks_in(output) <= line_breaks, (
                f"the edit at {entry.scalar.path} mixed line endings"
            )
        return is_local(source, output, entry)
    return None


#: Every edit, by the name a baseline lists it under. Each returns whether it
#: left the rest of the document alone, or `None` without a place to make it.
EDITS: dict[str, Callable[[bytes, Places], bool | None]] = {
    "add": add_key,
    "anchor": set_anchor,
    "anchor_clear": clear_anchor,
    "comment": set_comment,
    "comment_above": set_comment_above,
    "delete": delete_entry,
    "replace": replace_value,
}


def edits_that_spread(source: bytes) -> set[str]:
    """The names of the edits that change more of `source` than they should."""
    places = find_places(source)
    return {name for name, edit in EDITS.items() if edit(source, places) is False}
