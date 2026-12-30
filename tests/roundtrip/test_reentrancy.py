"""Python code that touches a round-trip document while one of its own calls runs.

Converting a key or value can run arbitrary Python (``__eq__``, ``__index__``,
``__float__``, callbacks), and that code may read or change the very document
being edited. Every such sequence either works or raises an ordinary exception;
none may escape as a ``PanicException``, which ``except Exception`` cannot catch.
"""

import operator
import threading

import pytest

import yamlrocks

RT = yamlrocks.OPT_ROUND_TRIP
SOURCE = b"a: [1]\nb: {x: 1}\n"


def load(source=SOURCE, option=RT):
    """Load `source` as a round-trip document."""
    return yamlrocks.loads(source, option=option)


def reread(doc):
    """Re-emit `doc` and read it back as plain data."""
    return yamlrocks.loads(doc.to_yaml())


def touch(doc):
    """Read `doc` through the accessors that borrow it."""
    doc.get("b", None)
    repr(doc.node)


class ReadsDocument:
    """A float whose conversion reads the document through its views."""

    def __init__(self, doc, result=1.5):
        self.doc = doc
        self.result = result

    def __float__(self):
        touch(self.doc)
        return float(self.result)


class ReadsDocumentAsIndex:
    """An integer whose conversion reads the document through its views."""

    def __init__(self, doc, result):
        self.doc = doc
        self.result = result

    def __index__(self):
        touch(self.doc)
        return self.result


class CountingKey:
    """A key that equals `name`, reads the document, and counts its calls."""

    def __init__(self, doc, name):
        self.doc = doc
        self.name = name
        self.eq_calls = 0
        self.hash_calls = 0

    def __eq__(self, other):
        self.eq_calls += 1
        touch(self.doc)
        return other == self.name

    def __hash__(self):
        self.hash_calls += 1
        touch(self.doc)
        return hash(self.name)


class CountingIndex:
    """A sequence index that reads the document and counts its conversions."""

    def __init__(self, doc, index):
        self.doc = doc
        self.index = index
        self.calls = 0

    def __index__(self):
        self.calls += 1
        touch(self.doc)
        return self.index


# -- Assigning views, cursors and documents ------------------------------------
#
# A view, cursor, or document is a live handle onto a tree that is about to be
# written. What is assigned is a copy, made before anything changes. What the
# copies look like is tested in `test_copy_nodes.py`.

STREAM = b"a: 0\n---\nb: [1]\n"


def test_assigning_a_view_of_the_same_document_copies_it():
    """`doc["c"] = doc["b"]` writes a copy of what the view stands for."""
    doc = load()
    doc["c"] = doc["b"]
    assert doc.to_yaml() == SOURCE + b"c: {x: 1}\n"


def test_assigning_a_view_of_another_document_copies_it():
    """A view of an unrelated document is copied, and that document stays as it was."""
    other = load(b"settings: {debug: true}\n")
    doc = load()
    doc["c"] = other["settings"]
    assert doc.to_yaml() == SOURCE + b"c: {debug: true}\n"
    assert other.to_yaml() == b"settings: {debug: true}\n"


def test_assigning_a_view_nested_in_a_list_or_dict_copies_it():
    """A view inside an assigned list or dict is copied there."""
    doc = load()
    doc["c"] = [1, doc["b"]]
    doc["d"] = {"inner": {"deeper": doc["b"]}}
    doc["a"][0] = [doc["b"]]
    assert reread(doc) == {
        "a": [[{"x": 1}]],
        "b": {"x": 1},
        "c": [1, {"x": 1}],
        "d": {"inner": {"deeper": {"x": 1}}},
    }


def test_assigning_a_cursor_copies_its_node():
    """A node cursor is copied, as an item value and as `node.value`."""
    doc = load()
    doc["c"] = doc.node["a"][0]
    doc.node["a"].value = doc["b"]
    assert reread(doc) == {"a": {"x": 1}, "b": {"x": 1}, "c": 1}


def test_assigning_a_whole_document_copies_it():
    """A document is copied, itself included. A stream is several nodes, so it is refused."""
    doc = load()
    with pytest.raises(TypeError, match="holds 2 documents"):
        doc["c"] = load(STREAM)
    assert doc.to_yaml() == SOURCE

    doc["c"] = doc
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "c": {"a": [1], "b": {"x": 1}}}


def test_assigning_a_view_into_its_own_child_ends():
    """A view assigned below itself gives a copy of how it was, not an endless one."""
    doc = load()
    doc["b"]["self"] = doc["b"]
    assert reread(doc) == {"a": [1], "b": {"x": 1, "self": {"x": 1}}}


def test_assigning_within_a_stream_copies():
    """A document of a stream is copied into another one, and over it as a whole."""
    stream = load(STREAM)
    stream[1]["copy"] = stream[0]
    stream[0] = stream[1]
    assert yamlrocks.loads_all(stream.to_yaml()) == [{"b": [1], "copy": {"a": 0}}] * 2


def test_the_document_stays_usable_after_a_copy():
    """After copies, plain data assigns, and the document reads, writes and emits normally."""
    doc = load()
    doc["c"] = doc["b"]
    doc["c"] = doc["c"].to_dict()
    doc["d"] = doc.node["a"][0].value
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "c": {"x": 1}, "d": 1}


def test_a_parsed_node_that_cannot_be_assigned_is_an_ordinary_exception():
    """A refusal is caught by `except Exception`, never a `BaseException`."""
    doc = load()
    try:
        doc["c"] = [doc["b"], doc.node, {doc.node: 1}]
    except Exception as error:
        caught = error
    assert isinstance(caught, TypeError)
    assert doc.to_yaml() == SOURCE


def test_assigning_a_stale_view_raises_key_error():
    """A view whose node is gone raises as reading through it does, and nothing is written."""
    doc = load()
    view = doc["b"]
    del doc["b"]
    with pytest.raises(KeyError):
        doc["c"] = view
    assert reread(doc) == {"a": [1]}


@pytest.mark.parametrize("copy_first", [True, False])
def test_a_value_that_changes_the_document_next_to_a_copy_writes_nothing(copy_first):
    """No copy is written when converting the value before or behind it changed the document."""
    doc = load()

    class Writes:
        def __float__(self):
            del doc["b"]
            return 1.0

    values = [doc["b"], Writes()] if copy_first else [Writes(), doc["b"]]
    with pytest.raises(RuntimeError, match="changed while"):
        doc["c"] = values
    assert reread(doc) == {"a": [1]}


# -- Conversions that read the document ----------------------------------------


def test_a_value_whose_float_reads_the_document_is_assigned():
    """A value's `__float__` may read the document it is assigned into."""
    doc = load()
    doc["c"] = ReadsDocument(doc)
    assert reread(doc)["c"] == 1.5


def test_a_value_whose_index_reads_the_document_is_assigned_into_a_list():
    """A value's `__index__` may read the document during a sequence write."""
    doc = load()
    doc["a"][0] = ReadsDocumentAsIndex(doc, 7)
    assert reread(doc)["a"] == [7]


def test_a_cursor_value_whose_float_reads_the_document_is_set():
    """A value's `__float__` may read the document while `node.value` is set."""
    doc = load()
    doc.node["b"]["x"].value = ReadsDocument(doc, result=2.5)
    assert reread(doc)["b"] == {"x": 2.5}


def test_a_document_of_a_stream_is_replaced_by_a_value_that_reads_it():
    """Replacing a whole document works when the value reads the stream."""
    stream = load(b"a: 0\n---\nb: {x: 1}\n")

    class ReadsStream:
        def __float__(self):
            assert stream[1]["b"]["x"] == 1
            return 3.0

    stream[0] = ReadsStream()
    assert yamlrocks.loads_all(stream.to_yaml()) == [3.0, {"b": {"x": 1}}]


def test_a_key_whose_eq_reads_the_document_is_matched_on_write():
    """A key's `__eq__` may read the document while an entry is replaced."""
    doc = load()
    doc[CountingKey(doc, "b")] = 2
    assert reread(doc) == {"a": [1], "b": 2}


def test_a_key_whose_eq_reads_the_document_is_matched_on_read():
    """A key's `__eq__` may read the document while an entry is looked up."""
    doc = load()
    assert doc[CountingKey(doc, "b")].to_dict() == {"x": 1}
    assert doc["b"][CountingKey(doc, "x")] == 1


def test_a_key_whose_eq_reads_the_document_is_matched_on_delete():
    """A key's `__eq__` may read the document while an entry is deleted."""
    doc = load()
    del doc[CountingKey(doc, "b")]
    assert reread(doc) == {"a": [1]}


def test_an_index_whose_index_reads_the_document_deletes_an_item():
    """An index's `__index__` may read the document while an item is deleted."""
    doc = load(b"a: [1, 2]\nb: {x: 1}\n")
    del doc["a"][CountingIndex(doc, 0)]
    assert reread(doc)["a"] == [2]


def test_an_index_whose_index_reads_the_document_reads_an_item():
    """An index's `__index__` may read the document while an item is read."""
    doc = load(b"a: [1, 2]\nb: {x: 1}\n")
    assert doc["a"][CountingIndex(doc, 1)] == 2
    assert doc.node["a"][CountingIndex(doc, 1)].value == 2


def test_an_index_whose_index_reads_the_stream_selects_a_document():
    """An index's `__index__` may read the stream while a document is read or deleted."""
    stream = load(b"a: 0\n---\nb: {x: 1}\n")

    class StreamIndex:
        def __index__(self):
            assert stream[1]["b"]["x"] == 1
            return 0

    assert stream[StreamIndex()]["a"] == 0
    del stream[StreamIndex()]
    assert stream.to_dict() == {"b": {"x": 1}}


def test_dumps_and_to_json_of_the_document_inside_a_conversion():
    """`dumps` and `to_json` of the document work from inside its own assignment."""
    doc = load()
    seen = []

    class Dumps:
        def __float__(self):
            seen.append(yamlrocks.dumps(doc))
            seen.append(yamlrocks.to_json(doc))
            return 2.0

    doc["c"] = Dumps()
    assert seen == [SOURCE, b'{"a":[1],"b":{"x":1}}']
    assert reread(doc)["c"] == 2.0


def test_a_tag_handler_reading_the_document_inside_a_conversion():
    """A `tag_handler` may read the document while it is being assigned into."""
    doc = load()

    class Loads:
        def __float__(self):
            loaded = yamlrocks.loads(
                b"x: !t 1\n", tag_handler=lambda tag, value: doc["b"]["x"]
            )
            return float(loaded["x"])

    doc["c"] = Loads()
    assert reread(doc)["c"] == 1.0


def test_represent_and_default_callbacks_may_touch_the_document_being_dumped():
    """`represent=` and `default=` callbacks may read and edit a document being dumped."""
    doc = load()

    def represent(value):
        if value == {"x": 1}:
            doc["seen"] = doc["b"]["x"]
        return None

    assert yamlrocks.dumps(doc["b"], represent=represent) == b"x: 1\n"

    def default(value):
        doc["defaulted"] = True
        return doc["b"].to_dict()

    assert yamlrocks.dumps({"v": object()}, default=default) == b"v:\n  x: 1\n"
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "seen": 1, "defaulted": True}


# -- Conversions that change the document --------------------------------------


def test_a_value_that_changes_the_document_raises_and_writes_nothing():
    """A write whose value's conversion changed the document raises; the write is not made."""
    doc = load()

    class Writes:
        def __float__(self):
            doc["other"] = 1
            return 1.0

    with pytest.raises(RuntimeError, match="changed while"):
        doc["c"] = Writes()
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "other": 1}


def test_a_value_that_shifts_a_sequence_does_not_overwrite_the_wrong_item():
    """A sequence write whose value deleted an earlier item raises instead of hitting its neighbour."""
    doc = load(b"a: [1, 2, 3]\n")

    class Shifts:
        def __float__(self):
            del doc["a"][0]
            return 9.0

    with pytest.raises(RuntimeError, match="changed while"):
        doc["a"][1] = Shifts()
    assert reread(doc) == {"a": [2, 3]}


def test_replacing_a_document_after_an_earlier_one_was_deleted_writes_nothing():
    """`stream[1] = value` raises when the value's conversion deletes `stream[0]`."""
    stream = load(b"a: 0\n---\nb: 1\n---\nc: 2\n")

    class DeletesFirst:
        def __float__(self):
            del stream[0]
            return 5.0

    with pytest.raises(RuntimeError, match="changed while"):
        stream[1] = DeletesFirst()
    assert yamlrocks.loads_all(stream.to_yaml()) == [{"b": 1}, {"c": 2}]


def test_a_key_that_changes_the_document_on_delete_removes_nothing():
    """A delete whose key's `__eq__` changed the document raises and removes nothing."""
    doc = load()

    class Writes:
        def __eq__(self, other):
            doc["other"] = 1
            return other == "b"

        __hash__ = None

    with pytest.raises(RuntimeError, match="changed while"):
        del doc[Writes()]
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "other": 1}


@pytest.mark.parametrize(
    ("merged", "in_tuple", "edit"),
    [
        pytest.param('"<<": 1', False, operator.delitem, id="delete_merge_string"),
        pytest.param("k: 1", False, operator.delitem, id="delete_scalar"),
        pytest.param("? [k]\n  : 1", True, operator.delitem, id="delete_collection"),
        pytest.param(
            "? [k]\n  : 1",
            True,
            lambda view, key: operator.setitem(view, key, 2),
            id="assign_collection",
        ),
    ],
)
def test_a_merged_key_is_not_refused_for_a_document_its_key_changed(
    merged, in_tuple, edit
):
    """An edit of a merged key raises when the key's `__eq__` changed the document."""
    doc = load(f"base: &b\n  {merged}\nz:\n  <<: *b\nother: 1\n")

    class Meddling:
        def __eq__(self, other):
            doc["other"] = 2
            return other in ("<<", "k")

        __hash__ = None

    key = (Meddling(),) if in_tuple else Meddling()
    with pytest.raises(RuntimeError, match="changed while"):
        edit(doc["z"], key)


def test_get_raises_when_the_key_changed_the_document():
    """`get()` raises instead of returning the default when the lookup was disturbed."""
    doc = load()

    class Writes:
        def __eq__(self, other):
            doc["other"] = 1
            return False

        __hash__ = None

    with pytest.raises(RuntimeError, match="changed while"):
        doc.get(Writes(), "default")
    assert doc.get("missing", "default") == "default"


def test_in_raises_when_the_key_changed_the_document():
    """`in` raises instead of answering for a tree the key's `__eq__` already changed."""
    doc = load()

    class Deletes:
        def __eq__(self, other):
            if other == "b" and "b" in doc:
                del doc["b"]
            return other == "b"

        __hash__ = None

    with pytest.raises(RuntimeError, match="changed while"):
        Deletes() in doc  # noqa: B015
    assert reread(doc) == {"a": [1]}


def test_a_cursor_value_that_changes_the_document_writes_nothing():
    """`node.value = value` raises when the value's conversion changed the document."""
    doc = load()
    cursor = doc.node["a"]

    class Writes:
        def __float__(self):
            doc["other"] = 1
            return 1.0

    with pytest.raises(RuntimeError, match="changed while"):
        cursor.value = Writes()
    assert reread(doc) == {"a": [1], "b": {"x": 1}, "other": 1}


# -- Each Python object is converted once --------------------------------------


def test_a_sequence_index_is_converted_once():
    """A sequence write calls the index's `__index__` exactly once."""
    doc = load()
    index = CountingIndex(doc, 0)
    doc["a"][index] = 5
    assert index.calls == 1
    assert reread(doc)["a"] == [5]


def test_a_mapping_key_is_compared_once_per_key_and_never_hashed():
    """Matching a key against a one-key mapping calls `__eq__` once and `__hash__` never."""
    doc = load()
    key = CountingKey(doc, "x")
    doc["b"][key] = 2
    assert (key.eq_calls, key.hash_calls) == (1, 0)

    key = CountingKey(doc, "x")
    assert doc["b"][key] == 2
    assert (key.eq_calls, key.hash_calls) == (1, 0)

    key = CountingKey(doc, "x")
    del doc["b"][key]
    assert (key.eq_calls, key.hash_calls) == (1, 0)


def test_a_new_mapping_key_is_converted_once():
    """A key added to a mapping runs `__eq__` per existing key and `__index__` once."""
    doc = load(b"m: {k: 1}\nb: {x: 1}\n")

    class IntKey(CountingIndex):
        eq_calls = 0

        def __eq__(self, other):
            type(self).eq_calls += 1
            return False

        __hash__ = None

    key = IntKey(doc, 7)
    doc["m"][key] = "seven"
    assert (key.calls, IntKey.eq_calls) == (1, 1)
    assert reread(doc)["m"] == {"k": 1, 7: "seven"}


# -- Key comparisons, null keys and removal --------------------------------------


class FailingKey(str):
    """A `str` subclass whose comparison raises."""

    def __eq__(self, other):
        raise ValueError("comparison failed")

    __hash__ = str.__hash__


@pytest.mark.parametrize("operation", ["set", "get", "get with default", "delete"])
def test_a_key_comparison_that_raises_is_raised_and_changes_nothing(operation):
    """A key whose `__eq__` raises propagates the error from every operation, with no edit made."""
    doc = load(b"x: 1\ny: 2\n")
    before = doc.to_yaml()
    key = FailingKey("x")
    with pytest.raises(ValueError, match="comparison failed"):
        if operation == "set":
            doc[key] = 5
        elif operation == "get":
            doc[key]
        elif operation == "get with default":
            doc.get(key, "default")
        else:
            del doc[key]
    assert doc.to_yaml() == before


def test_get_still_returns_the_default_for_a_missing_key():
    """`get()` returns its default when the key is simply not there."""
    doc = load(b"x: 1\n")
    assert doc.get("missing", "default") == "default"
    assert doc.get(7, "default") == "default"
    assert doc.get(["a", "list"], "default") == "default"


def test_get_on_a_stale_view_raises_like_indexing():
    """`get()` on a view whose node is gone raises `KeyError('stale view')`, as `[]` does."""
    doc = load()
    view = doc["b"]
    del doc["b"]
    with pytest.raises(KeyError, match="stale view"):
        view["x"]
    with pytest.raises(KeyError, match="stale view"):
        view.get("x", "fallback")


def test_get_on_a_view_made_stale_by_a_document_delete_raises():
    """A view into a stream goes stale when a document is deleted, and `get()` says so."""
    stream = load(b"a: {x: 1}\n---\nb: {y: 2}\n")
    view = stream[1]["b"]
    del stream[0]
    with pytest.raises(KeyError, match="stale view"):
        view.get("y", "fallback")


def test_get_on_a_live_view_still_returns_the_default_for_a_missing_key():
    """A missing child of a live container still gives `get()` its default."""
    doc = load()
    assert doc["b"].get("missing", "fallback") == "fallback"
    assert doc["a"].get(9, "fallback") == "fallback"


def test_a_null_key_is_replaced_and_removed_rather_than_duplicated():
    """Assigning `doc[None]` twice keeps one null key, and `del doc[None]` removes it."""
    doc = load(b"a: 1\n")
    doc[None] = 1
    doc[None] = 2
    assert doc.to_dict() == {"a": 1, None: 2}
    del doc[None]
    assert doc.to_dict() == {"a": 1}


def test_deleting_a_key_removes_every_duplicate_and_nothing_else():
    """`del doc[1]` removes all interleaved duplicates of the key in one pass."""
    doc = load(
        "".join(f"1: a{item}\nk{item}: b{item}\n" for item in range(2000)).encode()
    )
    del doc[1]
    assert doc.to_dict() == {f"k{item}": f"b{item}" for item in range(2000)}


def test_a_date_shaped_string_stays_a_string_under_timestamps():
    """A `str` that looks like a date is quoted when the document reads timestamps."""
    option = RT | yamlrocks.OPT_TIMESTAMPS
    doc = load(b"x: 0\n", option)
    doc["x"] = {"day": "2024-01-02", "moment": "2024-01-02 03:04:05"}
    assert load(doc.to_yaml(), option).to_dict() == {
        "x": {"day": "2024-01-02", "moment": "2024-01-02 03:04:05"}
    }


def test_a_date_shaped_string_stays_plain_without_timestamps():
    """Without OPT_TIMESTAMPS a date-shaped string is written plain, as before."""
    doc = load(b"x: 0\n")
    doc["x"] = "2024-01-02"
    assert doc.to_yaml() == b"x: 2024-01-02\n"


# -- Index conversions ------------------------------------------------------------


class IndexFailed(Exception):
    """The error a failing `__index__` raises in these tests."""


class FailingIndex:
    """An index whose `__index__` raises."""

    def __index__(self):
        raise IndexFailed("no index today")


def _sequence_and_stream():
    """A document with a sequence, and a stream, each with the container to index."""
    doc = load(b"a: [1, 2]\n")
    stream = load(b"a: 0\n---\nb: 1\n")
    return [(doc, doc["a"]), (stream, stream)]


@pytest.mark.parametrize("operation", ["read", "get", "set", "delete"])
@pytest.mark.parametrize("container", ["sequence", "stream"])
def test_an_index_whose_index_raises_is_raised_and_changes_nothing(
    operation, container
):
    """An exception from `__index__` propagates from every operation, with no edit made."""
    owner, target = _sequence_and_stream()[0 if container == "sequence" else 1]
    before = owner.to_yaml()
    with pytest.raises(IndexFailed, match="no index today"):
        if operation == "read":
            target[FailingIndex()]
        elif operation == "get":
            target.get(FailingIndex(), "default")
        elif operation == "set":
            target[FailingIndex()] = 5
        else:
            del target[FailingIndex()]
    assert owner.to_yaml() == before


def test_a_cursor_index_whose_index_raises_is_raised():
    """Indexing a node cursor propagates an exception from `__index__`."""
    doc = load(b"a: [1, 2]\n")
    with pytest.raises(IndexFailed):
        doc.node["a"][FailingIndex()]


def test_an_absent_or_non_index_key_is_still_a_miss():
    """`get()` returns its default for an index past the end or a key that is no index."""
    for _owner, target in _sequence_and_stream():
        assert target.get(5, "default") == "default"
        assert target.get(1.5, "default") == "default"


def test_a_read_whose_index_deletes_a_document_raises():
    """`stream[i]` raises when `__index__` deleted a document, instead of reading its neighbour."""
    stream = load(b"a: 0\n---\nb: 1\n")

    class DeletesFirst:
        def __index__(self):
            del stream[0]
            return 0

    with pytest.raises(RuntimeError, match="changed while"):
        stream[DeletesFirst()]
    assert stream.to_dict() == {"b": 1}


def test_a_read_whose_index_shifts_a_sequence_raises():
    """`seq[i]` and `node[i]` raise when `__index__` shifted the sequence under them."""
    doc = load(b"a: [1, 2, 3]\n")

    class DeletesFirst:
        def __index__(self):
            del doc["a"][0]
            return 0

    with pytest.raises(RuntimeError, match="changed while"):
        doc["a"][DeletesFirst()]
    with pytest.raises(RuntimeError, match="changed while"):
        doc.node["a"][DeletesFirst()]
    assert doc.to_dict() == {"a": [3]}


# -- No panic escapes ----------------------------------------------------------


def _reentrant_cases():
    """Every reentrant sequence above, each as a call that may raise anything."""
    doc = load()

    class Writes:
        def __float__(self):
            doc["w"] = 1
            return 1.0

        def __index__(self):
            doc["w"] = 1
            return 0

        def __eq__(self, other):
            doc["w"] = 1
            return False

        __hash__ = None

    def assign(target, key, value):
        target[key] = value

    def set_value(cursor, value):
        cursor.value = value

    stream = load(b"a: 0\n---\nb: [1]\n---\nc: 2\n")
    return [
        lambda: assign(doc, "c", doc["b"]),
        lambda: assign(doc, "c", doc.node),
        lambda: set_value(doc.node["a"], doc["b"]),
        lambda: assign(doc, "c", [doc["b"]]),
        lambda: assign(stream[1], "copy", stream[0]),
        lambda: assign(doc, "c", ReadsDocument(doc)),
        lambda: assign(doc["a"], 0, ReadsDocumentAsIndex(doc, 3)),
        lambda: assign(doc, CountingKey(doc, "b"), 1),
        lambda: doc[CountingKey(doc, "a")],
        lambda: doc.__delitem__(CountingKey(doc, "c")),
        lambda: doc["a"].__delitem__(CountingIndex(doc, 0)),
        lambda: assign(doc, "c", Writes()),
        lambda: assign(doc["a"], Writes(), 1),
        lambda: assign(doc, Writes(), 1),
        lambda: doc[Writes()],
        lambda: doc.get(Writes()),
        lambda: doc.__delitem__(Writes()),
        lambda: set_value(doc.node["b"], Writes()),
        lambda: assign(stream, 1, Writes()),
        lambda: stream[Writes()],
        lambda: stream.__delitem__(Writes()),
        lambda: yamlrocks.dumps(doc["b"], represent=lambda value: assign(doc, "r", 1)),
        lambda: yamlrocks.dumps(
            {"v": object()}, default=lambda value: assign(doc, "d", doc["b"])
        ),
        lambda: repr(doc["b"]),
        lambda: repr(doc.node),
    ]


def test_no_reentrant_call_escapes_as_a_base_exception():
    """Every reentrant sequence either works or raises an ordinary `Exception`."""
    for case in _reentrant_cases():
        try:
            case()
        except Exception:
            pass


def test_threads_sharing_one_document_never_panic():
    """Threads reading and writing one document raise only ordinary exceptions."""
    doc = load(b"a: [1, 2, 3]\nb: {x: 1}\nc: text\n")
    escaped: list[BaseException] = []
    stop = threading.Event()

    def work(worker):
        operations = [
            lambda: doc["b"]["x"],
            lambda: doc.__setitem__("c", worker),
            lambda: doc["a"].__setitem__(0, doc["b"]),
            lambda: doc.to_dict(),
            lambda: doc.node["b"]["x"].value,
            lambda: doc.to_yaml(),
            lambda: len(doc["a"]),
        ]
        turn = 0
        while not stop.is_set():
            try:
                operations[(worker + turn) % len(operations)]()
            except Exception:
                pass
            except BaseException as error:
                escaped.append(error)
                return
            turn += 1

    threads = [threading.Thread(target=work, args=(worker,)) for worker in range(8)]
    for thread in threads:
        thread.start()
    stop.wait(0.5)
    stop.set()
    for thread in threads:
        thread.join()
    assert escaped == []
    assert set(reread(doc)) == {"a", "b", "c"}
