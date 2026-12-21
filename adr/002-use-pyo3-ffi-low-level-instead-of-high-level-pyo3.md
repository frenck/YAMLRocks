# ADR-002: Use pyo3-ffi (low-level) instead of high-level PyO3

**Date**: 2026-06-08
**Status**: Superseded by [ADR-009](009-start-on-high-level-pyo3-defer-pyo3-ffi-to-a-performance-pass.md)

**Context**: We need Python bindings. PyO3 offers both high-level ergonomic bindings and low-level FFI access.

**Decision**: Use `pyo3-ffi` (low-level), following orjson's approach.

**Rationale**:

- orjson proves this works and achieves maximum performance
- High-level PyO3 adds overhead: trait impls, error conversions, GILGuard acquisition, type checking on every call
- The loads() hot path constructs many Python objects (dicts, lists, strings). Every microsecond of overhead matters.
- We need vectorcall protocol support for keyword arguments
- We need CPython version-specific optimizations (immortal objects, free-threaded mode)

**Consequences**:

- Steeper learning curve, more boilerplate
- More careful memory management (reference counting by hand)
- Maximum performance ceiling

_Update (2026-12-21):_ This plan was not carried out.
[ADR-009](009-start-on-high-level-pyo3-defer-pyo3-ffi-to-a-performance-pass.md)
chose high-level PyO3 instead, and the bindings are high-level PyO3 today;
`pyo3-ffi` is no direct dependency. A few hot spots call CPython directly
through `pyo3::ffi`, each in a small `unsafe` block. Building lists and dicts
in `loads` ([ADR-012](012-pyo3-ffi-materialization-pass-for-the-fast-paths.md))
is one, the exact type checks in `dumps` another, filling the attributes of
annotated values a third. No vectorcall or immortal object code was written.
PyO3 handles the calls, and the module declares itself safe for free-threaded
Python (`gil_used = false`).
