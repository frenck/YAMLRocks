---
title: Security
description: YAMLRocks's safety model for parsing untrusted YAML.
---

YAMLRocks is designed so that calling `loads` on untrusted YAML is safe by default.
There is no opt-in "safe loader" to remember to choose, the way PyYAML makes you
pick `safe_load` over `load`. The fast path does not construct arbitrary Python
objects, and the parser enforces hard limits that contain pathological input.

## Threat model

YAMLRocks assumes the YAML text may be fully attacker-controlled and that the
attacker's goals are code execution, denial of service (memory or CPU
exhaustion), or crashing the interpreter. The mitigations below cover each.

| Attack                                                            | Mitigation                                                                                  |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Arbitrary object construction (`!!python/object/apply:os.system`) | No constructor exists; tags never instantiate Python objects.                               |
| "Billion laughs" alias bomb                                       | Alias expansion is charged against a node budget and rejected before the copy is allocated. |
| A large file included many times                                  | Every `!include` of a file after the first is charged to that budget.                       |
| Merge key (`<<`) chains between anchors                           | Aliases a merge reads are charged to that budget; each anchor is merged only once.          |
| Deeply nested input (`[[[[...`)                                   | A maximum nesting depth is enforced in both decode paths.                                   |
| Circular `!include` files                                         | Include cycles are detected and rejected with a clear error.                                |
| Malformed or invalid UTF-8                                        | Rejected with `YAMLRocksDecodeError`; never crashes.                                        |

## No code execution

Unlike PyYAML's `yaml.load` with the default loader, YAMLRocks has no mechanism to
construct arbitrary Python objects from tags. A payload such as
`!!python/object/apply:os.system [...]` returns inert data; nothing is executed.
The historical PyYAML remote-code-execution issues (CVE-2017-18342,
CVE-2020-1747, CVE-2020-14343) do not apply, because the code path they exploit
does not exist here.

Application tags are dropped by default, surfaced as `YAMLRocksTag` objects with
`OPT_PASSTHROUGH_TAG`, or routed through your own `tag_handler` callback. You stay
in control of how a tag is interpreted, and you only interpret the tags you opt
into:

```python
import yamlrocks

# An unrecognized tag yields inert data, never a constructed object.
yamlrocks.loads(b"value: !!python/object/apply:os.system ['echo hi']")
# {'value': ['echo hi']}
```

## Denial-of-service protections

A small YAML document can describe an enormous data structure through nested
aliases (the "billion laughs" attack) or through extreme nesting. YAMLRocks bounds
both. The limits are sized far above any realistic document, so they only ever
trigger on input that is trying to exhaust your memory or stack.

An alias bomb is rejected with a `YAMLRocksDecodeError` rather than being expanded:

<!-- verify: skip -->

```python
import yamlrocks

bomb = b"""
a: &a ["x","x","x","x","x","x","x","x","x"]
b: &b [*a,*a,*a,*a,*a,*a,*a,*a,*a]
c: &c [*b,*b,*b,*b,*b,*b,*b,*b,*b]
d: &d [*c,*c,*c,*c,*c,*c,*c,*c,*c]
e: &e [*d,*d,*d,*d,*d,*d,*d,*d,*d]
f: &f [*e,*e,*e,*e,*e,*e,*e,*e,*e]
g: &g [*f,*f,*f,*f,*f,*f,*f,*f,*f]
h: &h [*g,*g,*g,*g,*g,*g,*g,*g,*g]
"""

yamlrocks.loads(bomb)
# yamlrocks.YAMLRocksParseError: document expands to too many nodes
#                         (possible alias bomb) at line 9, column 8
```

A round-trip document (`OPT_ROUND_TRIP`) keeps each alias as a reference, so
the same bomb still loads and writes back byte for byte. Reading it as data is
held to the same budget: `to_dict()`, a view, `.value`, `walk()`, `to_json()`,
and `dumps()` of a view raise the same error, instead of handing back something
no encoder can write out. A `schema=` reads the aliases too, in every document of
the stream, so the documents of a round-trip load share one budget for that check.

A file that is included more than once repeats its content just like an alias
does, so it counts against the same budget of ten million nodes. The first
`!include` of a file is free, because that is real input. Every time after that
adds all the nodes the file expands to, including what its own includes and aliases
bring in. It does not matter how the file is reached: through another included
file, an `!include_dir_*`, or a symlink. Past the budget, the load raises
`YAMLRocksIncludeDepthError`, or the alias error above when an alias is what goes
over it. This holds for a round-trip load too.

A secret that is used more than once is counted the same way, against that same
budget. The first use of a secret is free, and every use after that adds all the
nodes of its value. A secret is an entry in one `secrets.yaml`: the same name in
two files is two secrets, and links to one file are that one file. A secret whose
value holds an alias is counted from its first use on, because other secrets can
repeat the same anchor. A load that goes over the budget this way raises the alias
error above, at the `!secret` that went over it.

The budget counts nodes, not bytes. A repeated file or secret that holds one very
long string is only a few nodes, so cap the size of your input files as well when you do not
trust them.

Deeply nested input hits the depth cap instead of overflowing the stack:

<!-- verify: skip -->

```python
import yamlrocks

yamlrocks.loads(b"a: " + b"[" * 5000 + b"]" * 5000)
# yamlrocks.YAMLRocksDecodeError: maximum nesting depth (1000) exceeded ...
```

Running out of memory raises `MemoryError` where the limit makes an allocation
fail, as `ulimit -v` and `RLIMIT_AS` do. That covers most of the large blocks that
grow with the input: scalar texts, the lists that hold a parsed tree, the tables of
keys, and the output. It does not cover everything. The process still aborts, as
in any native extension, when the allocation that fails is one of these:

- A small one.
- The copy of an anchored node that an alias makes when it holds a merge key.
- The copy of the objects that `dumps` and `to_json` make first.
- The tree that `dumps` builds from that copy when you pass `represent`.
- The scratch space for sorting keys.

When it is a Python object, it can raise a `PanicException`, which
`except Exception` does not catch. So treat the `MemoryError` as a help, not as a
guarantee. Many container limits never make an allocation fail at all: the kernel
kills the process instead, and no library can turn that into an exception. If you
handle untrusted input under a memory limit, also cap the size of the input before
you parse it. The parsed result takes many times the memory of its text.

The full YAML test suite plus fuzz testing confirm that no input crashes
or hangs the interpreter; a broken document always returns a `YAMLRocksDecodeError`,
never a segfault or an infinite loop. A dedicated differential fuzz target goes
further, checking that data is never silently corrupted in transit: anything
`loads` accepts must survive a `dumps`/`loads` round-trip with identical values.

### Threads with a small stack

Every thread has a stack: a fixed block of memory that nested calls use up. The
main thread usually has 8 MB, but a thread can have far less, for example after
`threading.stack_size(256 * 1024)`, or on Alpine Linux, where the default is
128 KB. Deep plain data still loads and dumps on such a thread.

A callback, like a `tag_handler` or `default=`, needs room on the thread's own
stack. So does a value like an `Enum`, a dataclass, or a `Decimal` that you dump
or assign. When it is nested deeper than that stack can hold, you get a clean
depth error instead. How deep a tag handler still runs depends on the stack:

| Stack size       | Levels                    |
| ---------------- | ------------------------- |
| 104 KB (or less) | none, not even at the top |
| 128 KB           | about 30                  |
| 256 KB           | about 200                 |
| 2 MB (or more)   | all of them               |

The main thread on Windows has 1 MB, which can be too little for a handler at
the deepest nesting YAMLRocks reads (1,000 levels).

If you see this error, give the thread a larger stack before you start it, with
`threading.stack_size(2 * 1024 * 1024)`. That call only sizes threads started
after it, and the main thread is already running. So when the error comes from
the main thread, do the load or dump on a new thread that you start after the
call.

This covers the calls YAMLRocks makes itself. A method that Python calls on its
own while YAMLRocks handles an object, like the `__iter__` of a `list` subclass
or the `__hash__` of a custom key, still runs at any depth.

CPython 3.14.0 itself can still abort in rare corners on a thread with a small
stack, inside its own C code. Python 3.14.1 and newer do not.

## Safe error messages

An error or a warning often names something from the document: a key, an anchor,
a file to include. A quoted scalar can hold any character through an escape
(`"\e[31m"`), so shown as it is, such a name could control your terminal or fake a
line in your log. Messages escape control characters, line breaks, and the
characters that change text direction, and cut a long name off with `...`, after
100 characters for a name and 1,000 for a path.

This covers the text YAMLRocks writes: `str()` of an error, and what it logs. The
attributes `file`, `include_stack`, and `schema_path`, and the names your callbacks get,
hold the text as it is in the input. Escape those yourself before you print them.
So does text a message takes from your own schema or options, such as a property
name in `required`: that is yours, not the document's.

## Includes and secrets

`!include`, `!secret`, and `!env_var` read the filesystem and environment, so
each is off unless you opt in, and each has its own flag: `OPT_INCLUDES` for the
`!include` family, `OPT_SECRETS` for `!secret`, and `OPT_ENV_VAR` for `!env_var`.
The flags are independent on purpose: enabling includes does not grant a
document access to your secrets store or environment. Turn on only what a given
input is trusted to reach, and scope `include_dir` to the directory you intend.
Include cycles (file A includes B includes A) are detected and rejected rather
than followed forever. A symlink that leads a recursive directory include back
to a directory it is already inside is skipped.

In round-trip mode, a `!secret` or `!env_var` is written back as the directive,
not as the value it resolved to, unless you assign a different value over it.
Assigning the value it already resolved to changes nothing, also inside a
mapping or list you assign as a whole, as long as the key or index is the same.
The value you read is plain data, and it is written plain where you assign it to
anything else: another key, another place in a list, an alias of the secret, a
key that a merge key brings in, or in place of an `!include` whose file has the
directive. Detaching an alias does keep the directive, or raises
`YAMLRocksIncludeError` when it cannot: see [Detaching an
alias](/guides/round-trip/#detaching-an-alias). A directive that was missing
at load reads as null, and is written as the directive as well.

A `!secret` can hold a mapping or a list. When you edit inside that content,
`save()` and `dump_includes()` write the edit to the `secrets.yaml` it was read
from. The document keeps the directive, so the content does not end up there. A
`secrets.yaml` you did not edit a secret of is not written for its secrets, and
the write is held to `include_dir` like that of an included file, as described
below. A `secrets.yaml` that a document also reads with `!include` is an
included file there, and written and listed like any other.

Right before writing, YAMLRocks reads the file again and compares it with what
it loaded, or wrote itself since. If another program changed or removed it, the
call raises `YAMLRocksIncludeError` and writes nothing, so a secret added
before the call is not lost. The file is not locked. A program that writes it
between that check and the write still loses its change, so programs that write
the same `secrets.yaml` have to take turns. An included file has no such check.

`dump_includes_map()` does not look at the disk. It returns the full text of an
edited `secrets.yaml`, every other secret in it included, so do not log what it
returns. The [round-trip
guide](/guides/round-trip/#secrets-and-environment-variables) has examples.

Every path the include resolver touches is confined to `include_dir`, and that
boundary is never guessed. `load()` with a file path uses the file's own
directory; `loads()`, and `load()` on an open file object, raise `TypeError` for
`OPT_INCLUDES` or `OPT_SECRETS` without an `include_dir`, rather than falling back
to the current working directory, which would make the boundary depend on where
the process happens to run. A target
that climbs out with `..`, an absolute path, or a symlink whose real location
lands outside the directory is rejected, and that check applies equally to files
discovered through `!include_dir_*` and to the `secrets.yaml` that `!secret`
searches for. A symlink planted inside the configuration tree cannot be used to
read `/etc/passwd` or anything else beyond the base.

The check covers the file that is read, not only the path that leads to it. After
opening an included file or a `secrets.yaml`, YAMLRocks asks the operating system
where that open file really is, refuses it when that is outside `include_dir`, and
reads the content from the same open file. Swapping a directory for a symlink
while a load is running therefore does not get a file outside the base read. This
works on Linux, macOS, and Windows.

On other platforms, on Linux without a readable `/proc/self/fd` (a minimal
`chroot`, for example), and on a Windows drive that cannot report the path of an
open file (some RAM disks), loading keeps working with the check of the path
before the open alone. There, do not load from a tree that an untrusted process
can change at the same moment.

Only regular files are read. An `!include` of a named pipe or a device raises
`YAMLRocksIncludeNotFoundError`, like any file that cannot be read, instead of
waiting for content that may never come or never end.

A `secrets.yaml` that exists and cannot be read, for that reason or any other,
raises `YAMLRocksIncludeNotFoundError` too. It is not skipped. The search for a
secret moves on to the directory above when a directory has no `secrets.yaml`,
or has one that was read and does not define the name. It never moves on past a
file it could not read, so a value from further up does not stand in for one
the nearer file may have been meant to give. One that is not valid UTF-8 or not
valid YAML stops the load as well, with a `YAMLRocksIncludeError`.

A directory include lists its directory by path. A process that swaps the
directory at that moment can influence which files are listed, and the name of a
file outside the base can end up in the error message. Its content cannot.

Writing included files and `secrets.yaml` back holds the same boundary. The document remembers the
real location of the `include_dir` it was loaded with, and `save()` and
`dump_includes()` resolve the directory of every included file and `secrets.yaml`
they are about to write. If one now leads outside, for example because a directory in the tree was
replaced by a symlink after the load, they raise
`YAMLRocksIncludeConfinementError` and write nothing. A symlink at the file's own
path is replaced, not written through. The file that replaces it gets the
permissions of the file the link led to, so a link to a private file does not
come back as a copy others can read. The root file is held to the boundary
too when it was loaded from inside `include_dir` and `save()` writes it back to
its own path. A root you keep outside `include_dir`, or a path you give to
`save()`, is yours to choose and is not checked.

Unlike a read, this is a check before the write, not a lock. A process that can
swap a directory in the short time between the two can still redirect a write, so
do not write back into a tree that an untrusted process can change at the same
moment.

`!env_var` is different in kind: when `OPT_ENV_VAR` is on, the document chooses
which environment variable to read by name, with no allowlist or prefix
restriction. A document you load can therefore surface any variable in the
process environment, including cloud credentials, tokens, and database
passwords. Enable `OPT_ENV_VAR` only for configuration you fully trust, and
prefer scrubbing or namespacing the environment before loading semi-trusted
input.

## Reporting

The repository's
[`SECURITY.md`](https://github.com/frenck/yamlrocks/blob/main/SECURITY.md) is the
single source of truth for the security policy: what is in scope, response
timelines, supported versions, and how advisories and CVEs are handled. Please
read it before reporting.

In short: disclose privately rather than opening a public issue, so a fix can
ship before the details are public. Use GitHub's
[private vulnerability reporting](https://github.com/frenck/yamlrocks/security/advisories/new)
for this repository, and where possible include a minimal reproduction (the exact
YAML input and the call that triggers it) plus the YAMLRocks version, Python
version, and platform. You can expect an acknowledgement within 7 days; please
allow at least 90 days before any public disclosure. Valid issues are credited in
the release notes and advisory unless you prefer to stay anonymous, and those at
Medium severity or above get a published GitHub Security Advisory with a CVE.

Parsing untrusted input is the whole job of a YAML library, so reports are taken
seriously: a crash, panic, hang, or unbounded memory or stack use on input that
should be rejected cleanly is in scope, as is any memory-safety issue at the
`unsafe` boundary with CPython and the operating system, or any escape from the
opt-in `OPT_INCLUDES` / `include_dir` sandbox. See `SECURITY.md` for the full scope and out-of-scope list.

## See also

- [Loading YAML](/guides/loading/): the parsing entry points and their defaults.
- [Includes](/guides/includes/): the opt-in `!include` resolver and `include_dir`.
- [Custom tags](/guides/tags/): `tag_handler` and `OPT_PASSTHROUGH_TAG`.
- [Exceptions](/reference/exceptions/): the `YAMLRocksDecodeError` these guards raise.
