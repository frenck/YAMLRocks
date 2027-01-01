"""Threads sharing one object, the case a free-threaded build makes real.

With the GIL, two threads never run inside the extension at once, so these
scenarios only interleave between calls. On a free-threaded build they overlap
for real. Either way the contract is the same: a call returns a result or raises
an ordinary exception. It never raises ``PanicException`` (a ``BaseException``
that ``except Exception`` misses), and it never crashes.

Each scenario runs in a subprocess, so a crash is reported as one failing test
and the threads do not add to the memory of the pytest run.
"""

from __future__ import annotations

import subprocess
import sys
import textwrap

# Shared by every scenario. `run` puts `work` on several threads at once and
# collects anything that is not an ordinary exception. `read_while_resized` is
# for the dict scenarios: one thread makes the call under test (`read`) while the
# others keep resizing the dict, until the reader is done. `check` looks at what
# each call returned, outside the window in which a resize counts as overlap.
# `read_set_while_resized` is the same for a set.
_PRELUDE = """
    import sys
    import threading

    FREE_THREADED = not getattr(sys, "_is_gil_enabled", lambda: True)()

    import yamlrocks

    # Importing the extension must not switch the GIL back on, or nothing below
    # would run in parallel and every scenario would pass without testing much.
    assert FREE_THREADED == (not getattr(sys, "_is_gil_enabled", lambda: True)())

    THREADS = 4
    ROUNDS = 1500

    # With the GIL, a thread keeps it for 5 ms by default. Hand it over far more
    # often, so the threads interleave and a waiting reader is not starved.
    sys.setswitchinterval(1e-5)

    def read_while_resized(shared, read, value, check=lambda result: None):
        stop = threading.Event()
        resizes = [0] * THREADS
        writer_errors = []
        overlapped = False

        # The pair the writers keep setting together, there from the start.
        shared.update(left=[0, 0], right=[0, 0])

        def resize(number):
            round_number = 0
            try:
                while not stop.is_set():
                    shared[f"new{number}_{round_number % 50}"] = value(round_number)
                    shared.pop(f"new{number}_{(round_number - 7) % 50}", None)
                    # One call that sets both. Another thread can still see
                    # them differ: without the GIL, CPython lets go of the
                    # dict halfway through update() when the writer has to
                    # wait for a lock, which `dict.copy()` shows as well.
                    pair = [number, round_number]
                    shared.update(left=pair, right=pair)
                    round_number += 1
                    resizes[number] = round_number
            except BaseException as error:
                writer_errors.append(f"{type(error).__name__}: {error}")

        writers = [threading.Thread(target=resize, args=(n,)) for n in range(1, THREADS)]
        for writer in writers:
            writer.start()
        try:
            for _ in range(ROUNDS):
                before = sum(resizes)
                result = read()
                overlapped = overlapped or sum(resizes) > before
                check(result)
        finally:
            stop.set()
            for writer in writers:
                writer.join()

        assert not writer_errors, writer_errors[:3]

        # Without the GIL the writers must have got in while a read was running,
        # or the scenario never raced at all.
        assert overlapped or not FREE_THREADED

    def read_set_while_resized(shared, read, check):
        stop = threading.Event()
        resizes = [0] * THREADS
        writer_errors = []
        overlapped = False

        def resize(number):
            round_number = 0
            try:
                while not stop.is_set():
                    shared.add((number, round_number % 50))
                    shared.discard((number, (round_number - 7) % 50))
                    round_number += 1
                    resizes[number] = round_number
            except BaseException as error:
                writer_errors.append(f"{type(error).__name__}: {error}")

        writers = [threading.Thread(target=resize, args=(n,)) for n in range(1, THREADS)]
        for writer in writers:
            writer.start()
        try:
            for _ in range(ROUNDS):
                before = sum(resizes)
                result = read()
                overlapped = overlapped or sum(resizes) > before
                check(result)
        finally:
            stop.set()
            for writer in writers:
                writer.join()

        assert not writer_errors, writer_errors[:3]
        assert overlapped or not FREE_THREADED

    def run(work, allowed=()):
        unexpected = []
        start = threading.Barrier(THREADS)

        def loop(number):
            start.wait()
            for round_number in range(ROUNDS):
                try:
                    work(number, round_number)
                except allowed:
                    pass
                except BaseException as error:
                    unexpected.append(f"{type(error).__name__}: {error}")
                    return

        threads = [threading.Thread(target=loop, args=(n,)) for n in range(THREADS)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()

        assert not unexpected, unexpected[:3]
"""


def _run_scenario(scenario: str) -> None:
    """Run ``scenario`` after the shared prelude, in a fresh interpreter."""
    script = textwrap.dedent(_PRELUDE) + textwrap.dedent(scenario) + '\nprint("OK")\n'
    proc = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        timeout=180,
        check=False,
    )

    assert proc.returncode == 0, proc.stderr.decode(errors="replace")[-2000:]
    assert proc.stdout.decode().strip().endswith("OK")


def test_dumps_of_a_dict_another_thread_resizes_succeeds():
    """dumps of a dict that other threads add to and remove from always succeeds."""
    _run_scenario(
        """
        shared = {f"key{n}": [n, {"x": n}] for n in range(200)}

        def read():
            return yamlrocks.dumps(shared)

        def check(result):
            # What the writers never touch is all there, and what they set is
            # whole. The pair they set together can differ: see the writers.
            written = yamlrocks.loads(result)
            for n in range(200):
                assert written.get(f"key{n}") == [n, {"x": n}], (n, written.get(f"key{n}"))
            for side in ("left", "right"):
                assert len(written[side]) == 2, written[side]

        read_while_resized(shared, read, value=lambda n: [1, 2, n], check=check)
        """
    )


def test_dumps_with_represent_of_a_dict_another_thread_resizes_succeeds():
    """dumps with a represent function walks a dict other threads resize."""
    _run_scenario(
        """
        class Point:
            def __init__(self, x):
                self.x = x

        def represent(value):
            if isinstance(value, Point):
                return yamlrocks.YAMLRocksMapping([("x", value.x)], tag="!point")
            return None

        shared = {f"key{n}": Point(n) for n in range(100)}

        def read():
            return yamlrocks.dumps(shared, represent=represent)

        read_while_resized(shared, read, value=Point)
        """
    )


def test_dumps_of_an_ordered_dict_another_thread_resizes_succeeds():
    """dumps of an OrderedDict that other threads resize always succeeds."""
    _run_scenario(
        """
        from collections import OrderedDict

        shared = OrderedDict((f"key{n}", [1, 2, n]) for n in range(200))
        shared.move_to_end("key0")

        def read():
            return yamlrocks.dumps(shared)

        def check(result):
            # What the writers never touch is all there, in the order it has. The
            # pair they set together can differ here: the update() of an
            # OrderedDict sets one key after the other.
            written = yamlrocks.loads(result)
            kept = [key for key in written if key.startswith("key")]
            assert kept == [f"key{n}" for n in [*range(1, 200), 0]], kept

        read_while_resized(shared, read, value=lambda n: [1, 2, n], check=check)
        """
    )


def test_dumps_of_a_set_another_thread_resizes_succeeds():
    """dumps of a set that other threads add to and remove from always succeeds."""
    _run_scenario(
        """
        shared = {(0, n) for n in range(200)}

        def read():
            return yamlrocks.dumps(shared)

        def check(result):
            # Every item is a pair, whatever moment the set was read at.
            for written in yamlrocks.loads(result):
                assert len(written) == 2, written

        read_set_while_resized(shared, read, check)
        """
    )


def test_to_json_of_a_set_another_thread_resizes_succeeds():
    """to_json of a set that other threads add to and remove from always succeeds."""
    _run_scenario(
        """
        import json

        shared = {(0, n) for n in range(200)}

        def read():
            return yamlrocks.to_json({"items": shared})

        def check(result):
            for written in json.loads(result)["items"]:
                assert len(written) == 2, written

        read_set_while_resized(shared, read, check)
        """
    )


def test_dumps_with_represent_of_a_set_another_thread_resizes_succeeds():
    """dumps with a represent function walks a set other threads resize."""
    _run_scenario(
        """
        shared = {(0, n) for n in range(200)}

        def read():
            return yamlrocks.dumps({"items": shared}, represent=lambda value: None)

        def check(result):
            for written in yamlrocks.loads(result)["items"]:
                assert len(written) == 2, written

        read_set_while_resized(shared, read, check)
        """
    )


def test_assigning_a_dict_another_thread_resizes_into_a_document_succeeds():
    """Assigning a dict other threads resize into a round-trip document succeeds."""
    _run_scenario(
        """
        shared = {f"key{n}": n for n in range(100)}
        document = yamlrocks.loads(b"a: 1\\n", option=yamlrocks.OPT_ROUND_TRIP)

        def read():
            document["a"] = shared

        def check(result):
            yamlrocks.loads(document.to_yaml())

        read_while_resized(shared, read, value=lambda n: n, check=check)
        """
    )


def test_merging_a_dict_another_thread_resizes_only_raises_runtime_error():
    """A `<<` source a tag handler returns, resized by other threads, merges or raises."""
    _run_scenario(
        """
        shared = {f"key{n}": n for n in range(100)}

        def read():
            try:
                return yamlrocks.loads(
                    b"{a: 1, <<: !shared x}", tags={"!shared": lambda _: shared}
                )
            except RuntimeError as error:
                # The source changed size mid-merge, which Python's own dict
                # iterator refuses the same way.
                assert "changed size" in str(error), error
                return None

        def check(result):
            assert result is None or result["a"] == 1, result

        read_while_resized(shared, read, value=lambda n: n, check=check)
        """
    )


def test_a_shared_document_only_raises_ordinary_exceptions():
    """Threads reading and editing one round-trip document never see a panic."""
    _run_scenario(
        """
        source = b"a: 1\\nb: [1, 2, 3]\\nc:\\n  d: x  # note\\nitems:\\n  - name: one\\n"
        document = yamlrocks.loads(source, option=yamlrocks.OPT_ROUND_TRIP)

        def work(number, round_number):
            step = (number + round_number) % 8
            if step == 0:
                document["a"] = round_number
            elif step == 1:
                document.to_yaml()
            elif step == 2:
                document["c"]["d"]
            elif step == 3:
                document[f"new{round_number % 5}"] = {"x": [1, 2]}
            elif step == 4:
                try:
                    del document[f"new{round_number % 5}"]
                except KeyError:
                    pass  # another thread deleted it first, or none added it yet
            elif step == 5:
                document.to_dict()
            elif step == 6:
                yamlrocks.dumps(document)
            else:
                document["items"][0]["name"] = f"name{round_number}"

        # A document that is busy on another thread says so with RuntimeError.
        run(work, allowed=(RuntimeError,))

        reloaded = yamlrocks.loads(document.to_yaml())
        assert reloaded["b"] == [1, 2, 3]
        assert reloaded["c"] == {"d": "x"}
        """
    )


def test_a_shared_annotated_dict_only_raises_ordinary_exceptions():
    """Threads reading, editing and dumping one annotated dict never see a panic."""
    _run_scenario(
        """
        shared = yamlrocks.loads(
            b"a: 1\\nb: [1, 2, 3]\\nc: {d: x}\\n", option=yamlrocks.OPT_ANNOTATED
        )

        def work(number, round_number):
            step = (number + round_number) % 5
            if step == 0:
                yamlrocks.dumps(shared)
            elif step == 1:
                shared[f"new{round_number % 20}"] = round_number
            elif step == 2:
                shared.pop(f"new{round_number % 20}", None)
            elif step == 3:
                shared["b"].__line__, shared.__line__
            else:
                list(shared["b"])
                try:
                    dict(shared)
                except RuntimeError:
                    # Python itself raises this when it copies a dict another
                    # thread resizes.
                    pass

        run(work)
        """
    )


def test_threads_looking_into_one_document_while_it_changes_read_whole_entries():
    """Lookups that build and share an index give a value their key had, or raise."""
    _run_scenario(
        """
        SIZE = 200
        base = "".join(f"  k{n}: {n}\\n" for n in range(SIZE))
        document = yamlrocks.loads(
            f"base: &b\\n{base}m:\\n  <<: *b\\n  alias: *b\\n",
            option=yamlrocks.OPT_ROUND_TRIP,
        )
        own, merged, cursor = document["base"], document["m"], document.node["m"]
        mismatches, reads = [], []

        def read(index):
            key = f"k{index}"
            found = (own[key], merged[key], cursor[key].value, f"no{index}" in merged)
            if found != (index, index, index, False):
                mismatches.append((key, found))
            reads.append(key)

        def shift():
            # An entry above all others comes and goes, so every key moves one
            # place and an index that outlived the edit would point one off.
            if "shift" in own:
                del own["shift"]
            else:
                own.insert("shift", -1, before="k0")

        # On one thread first: enough lookups for the indexes to exist, then
        # an edit that moves every entry, then the same lookups again.
        for _ in range(3):
            for index in range(SIZE):
                read(index)
            shift()
        assert not mismatches, mismatches[:3]

        def work(number, round_number):
            # One thread now and then writes, so indexes come and go. Each value
            # stays the number of its key, whichever edit a lookup sees.
            if number == 0 and round_number % 100 == 0:
                shift()
            read((number * 50 + round_number) % SIZE)

        before = len(reads)
        run(work, allowed=(RuntimeError,))
        assert not mismatches, mismatches[:3]
        # A write is refused while a reader holds the document, so on a build
        # without the GIL none may get through. The reads must.
        assert len(reads) > before
        """
    )
