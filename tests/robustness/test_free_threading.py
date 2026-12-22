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

# Shared by every scenario: run `work(thread_number)` on several threads at
# once, and collect anything that is not an ordinary exception.
_PRELUDE = """
    import threading
    import yamlrocks

    THREADS = 4
    ROUNDS = 1500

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

        def work(number, round_number):
            if number == 0:
                yamlrocks.loads(yamlrocks.dumps(shared))
            elif round_number % 2:
                shared[f"new{number}_{round_number % 50}"] = [1, 2, 3]
            else:
                shared.pop(f"new{number}_{(round_number - 1) % 50}", None)

        run(work)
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

        def work(number, round_number):
            if number == 0:
                yamlrocks.dumps(shared, represent=represent)
            elif round_number % 2:
                shared[f"new{number}_{round_number % 50}"] = Point(round_number)
            else:
                shared.pop(f"new{number}_{(round_number - 1) % 50}", None)

        run(work)
        """
    )


def test_assigning_a_dict_another_thread_resizes_into_a_document_succeeds():
    """Assigning a dict other threads resize into a round-trip document succeeds."""
    _run_scenario(
        """
        shared = {f"key{n}": n for n in range(100)}
        documents = [
            yamlrocks.loads(b"a: 1\\n", option=yamlrocks.OPT_ROUND_TRIP)
            for _ in range(THREADS)
        ]

        def work(number, round_number):
            if number == 0:
                documents[0]["a"] = shared
                yamlrocks.loads(documents[0].to_yaml())
            elif round_number % 2:
                shared[f"new{number}_{round_number % 50}"] = round_number
            else:
                shared.pop(f"new{number}_{(round_number - 1) % 50}", None)

        run(work)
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
                del document[f"new{round_number % 5}"]
            elif step == 5:
                document.to_dict()
            elif step == 6:
                yamlrocks.dumps(document)
            else:
                document["items"][0]["name"] = f"name{round_number}"

        # A document that is busy on another thread says so with RuntimeError,
        # and a key another thread already deleted is a KeyError.
        run(work, allowed=(RuntimeError, KeyError))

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
                dict(shared), list(shared["b"])

        # Copying a dict another thread resizes raises RuntimeError in Python
        # itself.
        run(work, allowed=(RuntimeError,))
        """
    )
