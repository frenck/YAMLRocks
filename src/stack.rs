//! On-demand native stack growth for recursive descent.
//!
//! The decoder, composer, emitter, and their tree-to-Python conversions all
//! recurse once per level of nesting. The [`MAX_DEPTH`](crate::limits::MAX_DEPTH) cap bounds
//! how deep that goes, but the cap alone assumes a generous (~8 MB) stack: a
//! thread with a smaller stack (a thread-pool worker, or musl's ~128 KB default)
//! can overflow *before* the cap fires. A stack overflow is not a panic: it
//! kills the whole interpreter process (SIGSEGV or SIGABRT), so it can never
//! surface as a catchable error.
//!
//! [`guard`] wraps a recursive step so that, whenever the remaining stack runs
//! low, a fresh segment is allocated and the recursion continues on it. The depth
//! cap still bounds total work; this only removes the dependency on the initial
//! stack size, so deeply nested untrusted input fails with a clean
//! "maximum nesting depth" error on every thread instead of crashing on some.
//!
//! Only Rust code and plain C API calls may run on such a segment. Python code
//! must not: CPython guards its C stack by the bounds of the thread's own one.
//! CPython 3.14.0 takes a grown segment for a fatal overflow and aborts. Later
//! releases do not check there at all, so a callback that recurses in C (the
//! `repr` of a deeply nested list) crashes instead of raising `RecursionError`.
//! So a descent asks [`on_grown_segment`] right before it runs a callback or
//! converts an object by a method of its own, and raises a clean depth error
//! there instead. Python code behind a plain C API call, such as the `__hash__`
//! of a key, is not looked for.

use std::cell::Cell;

/// Stack headroom below which [`guard`] allocates a new segment. Kept small so
/// shallow work on a small-stack worker thread (a thread-pool or musl thread)
/// does not allocate a segment, yet comfortably larger than a single recursion
/// step so the frames between two checks never exhaust the remaining stack.
const RED_ZONE: usize = 100 * 1024;

/// Size of each freshly allocated stack segment. Sized to hold the whole of a
/// `MAX_DEPTH` (1000) recursion in one segment: guarding every level adds a few
/// frames per level, so the worst recursive paths (the comment-attachment walk,
/// the AST-to-Python conversion) use tens of kilobytes per level. A segment is
/// allocated only when a guard actually fires (deeply nested input on a thread
/// whose remaining stack has fallen below [`RED_ZONE`]) and is freed when the
/// operation returns, so ordinary documents never pay for it.
const STACK_SIZE: usize = 32 * 1024 * 1024;

/// Run `f` on a stack guaranteed to have at least [`RED_ZONE`] bytes free,
/// growing onto a new [`STACK_SIZE`] segment first if it does not. Call at the
/// top of a recursive function so every level is covered. When ample stack
/// remains (the common, shallow case) this is a single cheap pointer comparison.
#[inline]
pub(crate) fn guard<R>(f: impl FnOnce() -> R) -> R {
    match remaining_stack() {
        Some(remaining) if remaining >= RED_ZONE => f(),
        remaining => grow(remaining, f),
    }
}

/// Run `f` on a new segment, as the thread's stack has only `remaining` bytes
/// left.
///
/// An unknown size (no platform stack bounds) grows too, but does not count as
/// leaving the thread's stack: there it says nothing about how deep the
/// descent is, and every callback would be refused.
#[cold]
#[inline(never)]
fn grow<R>(remaining: Option<usize>, f: impl FnOnce() -> R) -> R {
    let _on_segment = remaining.map(|_| OnGrownSegment::enter());
    stacker::grow(STACK_SIZE, f)
}

thread_local! {
    /// Whether this thread runs on a segment [`guard`] grew.
    static ON_GROWN_SEGMENT: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as running on a grown segment until it drops, also when a
/// panic unwinds past it.
struct OnGrownSegment {
    /// Whether it was on one already: a segment can run low too.
    before: bool,
}

impl OnGrownSegment {
    fn enter() -> Self {
        Self {
            before: ON_GROWN_SEGMENT.replace(true),
        }
    }
}

impl Drop for OnGrownSegment {
    fn drop(&mut self) {
        ON_GROWN_SEGMENT.set(self.before);
    }
}

/// Whether the caller runs on a segment [`guard`] grew, where no Python code
/// may run (see the [module documentation](self)). Ask right before the call:
/// [`guard`] itself does not, to stay a single comparison.
#[inline]
pub(crate) fn on_grown_segment() -> bool {
    ON_GROWN_SEGMENT.get()
}

/// Whether enough native stack remains to recurse one more level of a descent
/// that re-enters Python (the `represent` lowering, where every level may call
/// the callback, `default`, or a serializer).
///
/// Such a descent must *not* grow onto a new segment the way [`guard`] does, as
/// Python code must not run there (see the [module documentation](self)), and it
/// could not get past the first level that did. The caller checks headroom per
/// level and raises a clean depth error when it runs low. An unknown remaining
/// size (no platform stack bounds) counts as headroom, so the descent runs
/// unchecked there; every tier-one platform reports bounds.
#[inline]
pub(crate) fn python_call_headroom() -> bool {
    remaining_stack().is_none_or(|remaining| remaining > RED_ZONE)
}

#[cfg(not(all(target_os = "linux", target_env = "musl")))]
#[inline]
fn remaining_stack() -> Option<usize> {
    stacker::remaining_stack()
}

/// The remaining native stack, correcting for musl's main thread.
///
/// musl's `pthread_getattr_np` reports the main thread's stack as only the pages
/// touched so far, not the `RLIMIT_STACK` the kernel lets it grow to, and
/// `stacker` caches that bound on first use. A later, deeper call then sees
/// almost no headroom and the `represent` lowering refuses even a shallow
/// document, and [`guard`] leaves the thread's stack for one, where no callback
/// can run. A thread running on the kernel's grow-down `[stack]` mapping
/// therefore measures against the real rlimit bound; every other thread (and a
/// grown segment) keeps `stacker`'s answer, which musl reports correctly there.
///
/// Like `stacker`, the bound is computed once per thread, so a later change to
/// `RLIMIT_STACK` is not picked up.
#[cfg(all(target_os = "linux", target_env = "musl"))]
#[inline]
fn remaining_stack() -> Option<usize> {
    thread_local! {
        static GROWABLE_STACK: Option<(usize, usize)> = musl_growable_stack();
    }

    let marker = 0u8;
    let stack_pointer = std::ptr::addr_of!(marker) as usize;
    let on_growable_stack = GROWABLE_STACK
        .with(|bounds| bounds.filter(|&(limit, top)| (limit..top).contains(&stack_pointer)));
    match on_growable_stack {
        Some((limit, _)) => Some(stack_pointer - limit),
        None => stacker::remaining_stack(),
    }
}

/// The `(limit, top)` range the calling thread's stack can grow to, when that
/// thread runs on the kernel's grow-down `[stack]` mapping; `None` otherwise, or
/// when anything cannot be established (the caller then keeps `stacker`'s
/// bound).
///
/// Being the thread-group leader is not enough: a process forked from a worker
/// thread has its leader on that worker's fixed-size pthread stack. So the stack
/// pointer must lie inside the `[stack]` mapping from `/proc/self/maps`. The
/// limit is that mapping's top minus `RLIMIT_STACK`, or minus Linux's 8 MB
/// default when the rlimit is unlimited.
#[cfg(all(target_os = "linux", target_env = "musl"))]
fn musl_growable_stack() -> Option<(usize, usize)> {
    const DEFAULT_MAIN_STACK: usize = 8 * 1024 * 1024;

    // Only the thread-group leader can own the `[stack]` mapping; checking that
    // first keeps every worker thread from reading `/proc`.
    // SAFETY: argument-less syscalls with no memory access.
    let is_leader = unsafe { libc::getpid() as libc::c_long == libc::syscall(libc::SYS_gettid) };
    if !is_leader {
        return None;
    }

    let marker = 0u8;
    let stack_pointer = std::ptr::addr_of!(marker) as usize;
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let (start, top) = maps
        .lines()
        .filter(|line| line.ends_with("[stack]"))
        .find_map(|line| {
            let (start, end) = line.split_whitespace().next()?.split_once('-')?;
            let start = usize::from_str_radix(start, 16).ok()?;
            let end = usize::from_str_radix(end, 16).ok()?;
            Some((start, end))
        })?;
    if !(start..top).contains(&stack_pointer) {
        return None;
    }

    // SAFETY: `getrlimit` writes only into the `rlimit` passed to it, and the
    // result is read only after it reports success.
    let rlimit = unsafe {
        let mut rlimit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_STACK, &mut rlimit) != 0 {
            return None;
        }
        rlimit
    };
    let reserved = if rlimit.rlim_cur == libc::RLIM_INFINITY {
        DEFAULT_MAIN_STACK
    } else {
        rlimit.rlim_cur as usize
    };
    Some((top.saturating_sub(reserved), top))
}

use std::sync::Arc;

use smallvec::SmallVec;

use crate::decode::{TaggedNode, Value};

/// Drop a [`Value`] tree iteratively, never recursing.
///
/// The derived drop recurses once per level of nesting, so freeing a deeply
/// nested tree (bounded only by `MAX_DEPTH`) can overflow a small thread stack
/// and kill the interpreter. This moves every child onto an explicit heap
/// work-list instead: each popped node's children are taken out before the
/// node's shell drops, so the drop stays shallow regardless of depth. Call it
/// wherever an owned deep tree would otherwise drop on the stack (the build
/// paths grow the stack on demand via [`guard`], but a drop happens after
/// those return).
///
/// It also runs right after an allocation failed, when there may be no memory
/// for that list. What does not fit on it is dropped by
/// [`drop_in_little_memory`], which is slower but needs next to none.
///
/// A shared node (an anchor and its aliases) is walked into only by the last
/// hold on it; any other just lets go of its hold.
pub(crate) fn drop_value_tree(value: Value<'_>) {
    // A scalar drops shallowly as it is, with no work list to allocate.
    if !can_have_children(&value) {
        return;
    }

    // Pre-sized so small trees drop with a single work-list allocation instead
    // of doubling through the first pushes.
    let mut work = Vec::new();
    if work.try_reserve_exact(32).is_err() {
        return drop_in_little_memory(value);
    }

    work.push(value);
    while let Some(node) = work.pop() {
        match node {
            Value::Sequence(items) => {
                if work.try_reserve(items.len()).is_err() {
                    drop_in_little_memory(Value::Sequence(items));
                    continue;
                }
                work.extend(items);
            }
            Value::Mapping(pairs) => {
                if work.try_reserve(pairs.len().saturating_mul(2)).is_err() {
                    drop_in_little_memory(Value::Mapping(pairs));
                    continue;
                }
                for (key, val) in pairs {
                    work.push(key);
                    work.push(val);
                }
            }
            // The node just popped left room for one, so these two pushes do
            // not allocate.
            Value::Tagged(_, inner) => work.push(inner.value),
            Value::Shared(shared) => {
                if let Ok(shared) = Arc::try_unwrap(shared) {
                    work.push(shared.into_inner());
                }
            }
            // A leaf (scalar/null/bool/int/float): its shell drops shallowly here.
            _ => {}
        }
    }
}

/// Drop a [`Value`] tree as [`drop_value_tree`] does, for when there is no
/// memory for its work list.
///
/// This keeps only the collections it is in the middle of on a list, and takes
/// each child out before its shell drops. That list is as long as the tree is
/// deep, however wide it is, and its first levels need no allocation at all.
fn drop_in_little_memory(value: Value<'_>) {
    let mut open: SmallVec<[Children<'_>; 8]> = SmallVec::new();
    let mut next = Some(value);
    while let Some(node) = next {
        next = match node {
            Value::Sequence(items) => {
                open.push(Children::Items(items.into_iter()));
                None
            }
            Value::Mapping(pairs) => {
                open.push(Children::Pairs {
                    pairs: pairs.into_iter(),
                    value: None,
                });
                None
            }
            Value::Tagged(_, inner) => Some(inner.value),
            Value::Shared(shared) => Arc::try_unwrap(shared)
                .ok()
                .map(|shared| shared.into_inner()),
            // A leaf drops shallowly as it is.
            _ => None,
        };

        while next.is_none() {
            let Some(children) = open.last_mut() else {
                return;
            };
            next = children.next_with_children();
            if next.is_none() {
                open.pop();
            }
        }
    }
}

/// What is left to drop of a collection.
enum Children<'input> {
    Items(std::vec::IntoIter<Value<'input>>),
    Pairs {
        pairs: std::vec::IntoIter<(Value<'input>, Value<'input>)>,
        /// The value of the pair whose key is being dropped.
        value: Option<Value<'input>>,
    },
}

impl<'input> Children<'input> {
    /// The next child that can hold children of its own, after dropping the
    /// leaves in front of it.
    fn next_with_children(&mut self) -> Option<Value<'input>> {
        match self {
            Self::Items(items) => items.find(can_have_children),
            Self::Pairs { pairs, value } => {
                if value.is_some() {
                    return value.take();
                }

                for (key, val) in pairs {
                    if can_have_children(&key) {
                        *value = Some(val);
                        return Some(key);
                    }
                    if can_have_children(&val) {
                        return Some(val);
                    }
                }
                None
            }
        }
    }
}

/// Whether `value` can hold other values.
fn can_have_children(value: &Value<'_>) -> bool {
    matches!(
        value,
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(..) | Value::Shared(_)
    )
}

/// Pass `result` on, but when it is an error, first release each of `held`
/// with [`drop_value_tree`], leaving null in its place.
///
/// A decoder holds a key, or a whole pair, across a step that can fail. The
/// `?` after that step would drop what it holds the derived way, recursing
/// once per level of a value as deep as the nesting cap. A success costs only
/// the check of `result`.
#[inline(always)]
pub(crate) fn release_on_error<T, E, const N: usize>(
    result: Result<T, E>,
    held: [&mut Value<'_>; N],
) -> Result<T, E> {
    if result.is_err() {
        release(held);
    }
    result
}

#[cold]
#[inline(never)]
fn release<const N: usize>(held: [&mut Value<'_>; N]) {
    for value in held {
        drop_value_tree(std::mem::replace(value, Value::Null));
    }
}

/// Deep-copy a [`Value`] tree, growing the stack on demand.
///
/// The derived `clone` recurses once per level of nesting with no stack check,
/// so copying a deeply nested tree (an anchored value as it is recorded, or as
/// an alias expands it) can overflow a small thread stack just as a recursive
/// drop does. This walks the same shape, with every collection level guarded
/// ([`guard`]); a scalar is a leaf and copies without the check. The checks
/// make it slower than the derived `clone`, so callers keep that one for a
/// tree they know to be shallow.
///
/// A shared node (an anchor and its aliases) is not copied: the copy shares
/// it too.
pub(crate) fn clone_value_tree<'input>(value: &Value<'input>) -> Value<'input> {
    match value {
        Value::Sequence(items) => {
            guard(|| Value::Sequence(items.iter().map(clone_value_tree).collect()))
        }
        Value::Mapping(pairs) => guard(|| {
            Value::Mapping(
                pairs
                    .iter()
                    .map(|(key, val)| (clone_value_tree(key), clone_value_tree(val)))
                    .collect(),
            )
        }),
        Value::Tagged(tag, inner) => guard(|| copy_tagged(tag, inner, clone_value_tree)),
        leaf => leaf.clone(),
    }
}

/// Copy a tagged node with `copy`, which copies the tree under its tag.
fn copy_tagged<'input>(
    tag: &str,
    node: &TaggedNode<'input>,
    copy: fn(&Value<'input>) -> Value<'input>,
) -> Value<'input> {
    let node = TaggedNode {
        value: copy(&node.value),
        start: node.start,
    };
    Value::Tagged(tag.to_owned(), Box::new(node))
}

/// Deep-copy a [`Value`] tree like [`clone_value_tree`], but with each shared
/// node (an anchor and its aliases) written out in full as a copy of its own,
/// for code written for trees built from Python, which hold none: the fast
/// emitter. The copy can be as large as the aliases expand to, which the
/// decoder's node budget bounds.
pub(crate) fn expand_value_tree<'input>(value: &Value<'input>) -> Value<'input> {
    match value {
        Value::Shared(shared) => expand_value_tree(shared.value()),
        Value::Sequence(items) => {
            guard(|| Value::Sequence(items.iter().map(expand_value_tree).collect()))
        }
        Value::Mapping(pairs) => guard(|| {
            Value::Mapping(
                pairs
                    .iter()
                    .map(|(key, val)| (expand_value_tree(key), expand_value_tree(val)))
                    .collect(),
            )
        }),
        Value::Tagged(tag, inner) => guard(|| copy_tagged(tag, inner, expand_value_tree)),
        leaf => leaf.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::{drop_in_little_memory, drop_value_tree, guard, on_grown_segment, RED_ZONE};
    use crate::decode::Value;

    /// A tree `depth` levels deep that goes down through a sequence item, a
    /// mapping key, a mapping value and a tag in turn, with leaves beside
    /// each.
    fn deep_tree(depth: usize) -> Value<'static> {
        let leaf = || Value::String("leaf".to_owned().into());
        let mut tree = leaf();
        for level in 0..depth {
            tree = match level % 4 {
                0 => Value::Sequence(vec![leaf(), tree, leaf()]),
                1 => Value::Mapping(vec![(leaf(), leaf()), (tree, leaf())]),
                2 => Value::Mapping(vec![(leaf(), tree), (leaf(), leaf())]),
                _ => Value::tagged("!t".to_owned(), tree),
            };
        }
        tree
    }

    /// Run `release` on a deep tree in a thread whose stack is far too small
    /// to drop it by recursing.
    fn releases_without_recursing(release: fn(Value<'static>)) {
        let tree = deep_tree(100_000);
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || release(tree))
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn a_deep_tree_drops_without_recursing() {
        releases_without_recursing(drop_value_tree);
    }

    #[test]
    fn a_deep_tree_drops_without_recursing_in_little_memory() {
        releases_without_recursing(drop_in_little_memory);
    }

    /// Recurse through [`guard`] until it grows the stack, then run `bottom`.
    fn on_first_grown_segment(bottom: &mut dyn FnMut()) {
        guard(|| {
            if on_grown_segment() {
                return bottom();
            }

            // A frame the compiler cannot drop, so the stack does run low.
            let frame = std::hint::black_box([0u8; RED_ZONE / 10]);
            on_first_grown_segment(bottom);
            std::hint::black_box(&frame);
        });
    }

    #[test]
    fn a_shallow_guard_stays_on_the_thread_stack() {
        assert!(!guard(on_grown_segment));
    }

    #[test]
    fn a_grown_segment_is_known_until_it_is_left() {
        let mut reached = false;
        on_first_grown_segment(&mut || {
            reached = true;

            // A guard with room to spare stays on the segment, and leaving a
            // segment grown from this one leads back to it.
            assert!(guard(on_grown_segment));
            super::grow(Some(0), || assert!(on_grown_segment()));
            assert!(on_grown_segment());
        });

        assert!(reached);
        assert!(!on_grown_segment());
    }

    #[test]
    fn a_panic_on_a_grown_segment_leaves_it() {
        let outcome = std::panic::catch_unwind(|| {
            on_first_grown_segment(&mut || panic!("on the segment"));
        });

        assert!(outcome.is_err());
        assert!(!on_grown_segment());
    }

    #[test]
    fn a_segment_grown_without_stack_bounds_is_not_marked() {
        assert!(!super::grow(None, on_grown_segment));
    }
}
