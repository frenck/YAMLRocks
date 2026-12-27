use std::borrow::Cow;
use std::cell::OnceCell;

use pyo3::exceptions::PyMemoryError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyBytes, PyDict, PyFloat, PyFrozenSet, PyInt, PyList, PySet, PyString, PyTuple, PyType,
};
use typed_arena::Arena;

use crate::decode::key_signature::{Collection, KeySignature, KeySignatures, SeenKeys};
use crate::decode::{is_custom_tag, HandledTags, Value};
use crate::emit_util::canonical_float;
use crate::fallible::{self, OutOfMemory};
use crate::ffi::errors;
use crate::ffi::types::YAMLRocksTag;
use crate::key_text::{value_key_text, Reading};
use crate::limits::MAX_OBJECT_DEPTH;
use crate::scalar_key::{KeyEquality, ScalarKey};
use crate::scanner::ScalarStyle;
use crate::typeref;

use super::EncodeCtx;

/// Strong references to every Python object a [`Value`] tree built by
/// [`python_to_value`] reads from, held until the tree is gone.
///
/// The tree borrows the text of each `str` (and `bytes`) straight out of its
/// Python object instead of copying it, so the object has to outlive the tree.
/// The borrow checker enforces that by tying the tree's lifetime to `&self`.
/// Every object below the root lands here before it is converted, the entries
/// of a list or dict as a snapshot taken before any entry is converted, so a
/// callback that mutates or frees the container mid-walk cannot pull an object
/// out from under the tree.
///
/// Arenas rather than a `Vec` per container: one handle store grows in place
/// while earlier handles stay where they are (and stay borrowed), and the
/// snapshots of thousands of small containers share a few large allocations.
pub(crate) struct ObjectArena<'py> {
    objects: OnceCell<Arena<Bound<'py, PyAny>>>,
    entries: OnceCell<Arena<(Bound<'py, PyAny>, Bound<'py, PyAny>)>>,
}

impl<'py> ObjectArena<'py> {
    /// An empty arena. Each store is only allocated on its first use, so
    /// dumping a lone scalar or a tree without mappings does not pay for one
    /// it never fills.
    pub(crate) fn new() -> Self {
        Self {
            objects: OnceCell::new(),
            entries: OnceCell::new(),
        }
    }

    /// Keep `obj` alive for the arena's lifetime.
    fn keep(&self, obj: Bound<'py, PyAny>) -> &Bound<'py, PyAny> {
        self.objects.get_or_init(Arena::new).alloc(obj)
    }

    /// Snapshot the elements of a list.
    fn list(&self, list: &Bound<'py, PyList>) -> &[Bound<'py, PyAny>] {
        if list.is_empty() {
            return &[];
        }

        self.objects
            .get_or_init(Arena::new)
            .alloc_extend(list.iter())
    }

    /// Snapshot the entries of a dict.
    fn dict(&self, dict: &Bound<'py, PyDict>) -> &[(Bound<'py, PyAny>, Bound<'py, PyAny>)] {
        if dict.is_empty() {
            return &[];
        }

        let entries = self.entries.get_or_init(Arena::new);
        with_dict_locked(dict, || entries.alloc_extend(dict.iter()))
    }
}

/// Run `walk` with `dict` locked against other threads.
///
/// PyO3's dict iterator panics when the dict changes size under it. With the
/// GIL that takes Python code running mid-walk, which a snapshot rules out. On
/// a free-threaded build another thread can do it at any moment, so the walk
/// holds the dict's critical section (which is nothing at all with the GIL).
///
/// `walk` must not run Python code: that could give the critical section up,
/// and let the other thread in after all. Taking references to the entries, as
/// a snapshot does, is fine.
pub(crate) fn with_dict_locked<R>(dict: &Bound<'_, PyDict>, walk: impl FnOnce() -> R) -> R {
    pyo3::sync::critical_section::with_critical_section(dict, walk)
}

/// The entries of `dict`, snapshotted while no other thread can change it.
pub(crate) fn dict_entries<'py>(
    dict: &Bound<'py, PyDict>,
) -> Vec<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    with_dict_locked(dict, || dict.iter().collect())
}

/// Borrow a Python `str` as UTF-8, rejecting unpaired surrogates rather than
/// silently replacing them with U+FFFD. PyO3's `Display` (`to_string`) is lossy;
/// `to_str` is strict. This keeps any data loss visible, matching the strict
/// `bytes` branch and the decode side, so a `str` carrying a lone surrogate
/// (from `surrogateescape`/`surrogatepass`) errors instead of emitting mojibake
/// that no longer round-trips.
///
/// The text is the UTF-8 form CPython caches inside the object (for an ASCII
/// string, its own storage). A `str` is immutable and the cache, once made, is
/// never replaced or freed before the object is, also on a free-threaded build,
/// so the borrow is valid for as long as `s` is.
fn pystring_to_str<'a>(s: &'a Bound<'_, PyString>) -> PyResult<&'a str> {
    s.to_str().map_err(|error| {
        // The UTF-8 form of a string that is not ASCII is made here.
        if error.is_instance_of::<PyMemoryError>(s.py()) {
            return error;
        }

        errors::encode_error(
            "cannot serialize a str containing unpaired surrogates; convert it to \
             valid Unicode (or recover the original bytes and handle them \
             explicitly) before dumping"
                .to_string(),
        )
    })
}

// -- Python -> Value (for dumps) --

/// Convert a Python object into a [`Value`] tree for the encoders.
///
/// Strings in the tree borrow from the Python objects, which `arena` keeps
/// alive: the tree cannot outlive `obj` or `arena`.
pub fn python_to_value<'a, 'py>(
    py: Python<'py>,
    obj: &'a Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Value<'a>> {
    // Grow the native stack on demand so a deeply nested object (bounded by
    // `MAX_OBJECT_DEPTH`) cannot overflow a small thread stack while building the
    // value tree; the recursion re-enters here per level. See [`crate::stack`].
    crate::stack::guard(|| python_to_value_inner(py, obj, arena, ctx))
}

fn python_to_value_inner<'a, 'py>(
    py: Python<'py>,
    obj: &'a Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Value<'a>> {
    if ctx.depth >= MAX_OBJECT_DEPTH {
        return Err(errors::encode_error(
            "object is too deeply nested to serialize (possible self-reference)".to_string(),
        ));
    }
    let ctx = EncodeCtx {
        depth: ctx.depth + 1,
        ..ctx
    };

    if obj.is_none() {
        return Ok(Value::Null);
    }

    // Fast path: dispatch the exact builtin types by direct type-pointer
    // comparison, skipping the subclass-aware `cast` chain below. Subclasses
    // (IntEnum, numpy scalars, YAMLRocksAnnotatedStr, dataclasses, ...) fail every exact
    // check and fall through to the unchanged slow path, so behavior is
    // identical; only the common case gets faster.
    if typeref::is_exact_str(obj) {
        return Ok(Value::String(
            pystring_to_str(obj.cast::<PyString>()?)?.into(),
        ));
    }
    if typeref::is_exact_int(obj) {
        return int_to_value(obj);
    }
    if typeref::is_exact_float(obj) {
        return Ok(Value::Float(obj.extract()?));
    }
    if typeref::is_exact_bool(obj) {
        return Ok(Value::Bool(obj.cast::<PyBool>()?.is_true()));
    }
    if typeref::is_exact_list(obj) {
        return Ok(Value::Sequence(list_to_values(py, obj, arena, ctx)?));
    }
    if typeref::is_exact_dict(obj) {
        return Ok(Value::Mapping(dict_to_pairs(py, obj, arena, ctx)?));
    }

    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(Value::Bool(b.is_true()));
    }
    // IntEnum/StrEnum and numpy scalars subclass int/str, so these come first.
    if obj.cast::<PyInt>().is_ok() {
        return int_to_value(obj);
    }
    if obj.cast::<PyFloat>().is_ok() {
        return Ok(Value::Float(obj.extract()?));
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(Value::String(pystring_to_str(s)?.into()));
    }
    if let Ok(b) = obj.cast::<PyBytes>() {
        // Decode strictly: silently replacing invalid UTF-8 would corrupt
        // binary data on the way out. Reject it instead so the loss is visible.
        return match std::str::from_utf8(b.as_bytes()) {
            Ok(s) => Ok(Value::String(s.into())),
            Err(_) => Err(errors::encode_error(
                "cannot serialize bytes that are not valid UTF-8; decode them \
                 yourself (e.g. base64) before dumping"
                    .to_string(),
            )),
        };
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let items = seq_to_values(py, list.try_iter()?, arena, ctx)?;
        return Ok(Value::Sequence(items));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let items = seq_to_values(py, tuple.try_iter()?, arena, ctx)?;
        return Ok(Value::Sequence(items));
    }
    if obj.cast::<PyDict>().is_ok() {
        // A dict subclass (OrderedDict, defaultdict, ...) reaches here; route it
        // through the same snapshotting helper as an exact dict so converting an
        // entry cannot free or resize the dict mid-walk (a use-after-free / a
        // `PyDict_Next` panic across the FFI boundary).
        return Ok(Value::Mapping(dict_to_pairs(py, obj, arena, ctx)?));
    }
    if let Ok(set) = obj.cast::<PySet>() {
        let items = seq_to_values(py, set.try_iter()?, arena, ctx)?;
        return Ok(Value::Sequence(items));
    }
    if let Ok(set) = obj.cast::<PyFrozenSet>() {
        let items = seq_to_values(py, set.try_iter()?, arena, ctx)?;
        return Ok(Value::Sequence(items));
    }

    // A YAMLRocksTag emits a custom `!tag value`, the write-side inverse of
    // OPT_PASSTHROUGH_TAG. Its inner value is serialized with the normal rules.
    if let Ok(tag) = obj.cast::<YAMLRocksTag>() {
        return tagged_to_value(py, tag, arena, ctx);
    }

    // Everything below runs Python code: a callback, or an attribute or method
    // of the object.
    if crate::stack::on_grown_segment() {
        return Err(errors::too_deep_to_write());
    }

    // The `tags` registry maps an exact Python type to a callable returning a
    // YAMLRocksTag (or `(tag, value)` tuple). Consulted before dataclass
    // auto-serialization (below), so a registered dataclass becomes `!tag ...`
    // rather than a plain mapping.
    if let Some(registry) = ctx.tags {
        if let Some(func) = registry.bind(py).get_item(obj.get_type())? {
            let result = arena.keep(func.call1((obj,))?);
            return tag_callback_result(py, result, arena, ctx);
        }
    }

    if let Some(value) = special_type_to_value(py, obj, arena, ctx)? {
        return Ok(value);
    }

    if let Some(default_fn) = ctx.default {
        let result = arena.keep(default_fn.call1(py, (obj,))?.into_bound(py));
        return python_to_value(
            py,
            result,
            arena,
            EncodeCtx {
                default: None,
                ..ctx
            },
        );
    }

    Err(errors::unserializable_error(format!(
        "type {} is not YAML serializable",
        obj.get_type().name()?
    )))
}

/// Reject a tag the fast emitter cannot write as a single tag token, raising the
/// Python-facing error. The rule itself lives in
/// [`crate::encode::emittable_tag`], so the fuzz harness and this check cannot
/// drift apart.
pub(crate) fn validate_tag(tag: &str) -> PyResult<()> {
    crate::encode::emittable_tag(tag).map_err(errors::encode_error)
}

/// Convert a [`YAMLRocksTag`] into a [`Value::Tagged`], serializing its inner
/// value with the normal rules.
fn tagged_to_value<'a, 'py>(
    py: Python<'py>,
    tag_obj: &Bound<'py, YAMLRocksTag>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Value<'a>> {
    let tagged = tag_obj.get();
    let (tag, value) = (tagged.tag.clone(), tagged.value.clone_ref(py));
    validate_tag(&tag)?;
    let inner = python_to_value(py, arena.keep(value.into_bound(py)), arena, ctx)?;
    attach_tag(tag, inner)
}

/// Interpret a `tags` callback's return value, which may be a [`YAMLRocksTag`]
/// or a `(tag, value)` tuple; both produce a [`Value::Tagged`].
fn tag_callback_result<'a, 'py>(
    py: Python<'py>,
    result: &Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Value<'a>> {
    if let Ok(tag) = result.cast::<YAMLRocksTag>() {
        return tagged_to_value(py, tag, arena, ctx);
    }
    if let Ok(tuple) = result.cast::<PyTuple>() {
        if tuple.len() == 2 {
            let tag: String = tuple.get_item(0)?.extract()?;
            validate_tag(&tag)?;
            let inner = python_to_value(py, arena.keep(tuple.get_item(1)?), arena, ctx)?;
            return attach_tag(tag, inner);
        }
    }
    Err(bad_serializer_result())
}

/// The error for a `serializers` callback result that is neither a
/// [`YAMLRocksTag`] nor a `(tag, value)` tuple. One constructor shared by the
/// fast path and the represent lowering, so both raise the same type and
/// message for the same malformed registry.
pub(crate) fn bad_serializer_result() -> PyErr {
    errors::encode_error(
        "a tags callback must return a YAMLRocksTag or a (tag, value) tuple".to_string(),
    )
}

/// The error for a tag wrapped around a value that already carries one. One
/// constructor shared by the fast path and the represent lowering.
pub(crate) fn nested_tag_error() -> PyErr {
    errors::encode_error("cannot attach a tag to a value that already carries a tag".to_string())
}

/// Wrap a converted inner value in a tag. One node carries one tag: wrapping an
/// already-tagged value (a nested `YAMLRocksTag`, or an inner value whose type
/// serializes tagged) is rejected: the double-tag output (`!a !b v`) it would
/// produce is YAML that `loads` itself refuses. The represent path rejects the
/// same shapes.
fn attach_tag(tag: String, inner: Value<'_>) -> PyResult<Value<'_>> {
    if matches!(inner, Value::Tagged(..)) {
        crate::stack::drop_value_tree(inner);
        return Err(nested_tag_error());
    }
    Ok(Value::tagged(tag, inner))
}

/// Convert a Python `int` to a [`Value`], falling back to a big integer (its
/// literal text, see [`super::int_literal`]) when it does not fit in `i64`.
/// Python integers are arbitrary precision, so plain `i64` extraction would
/// raise `OverflowError`.
fn int_to_value(obj: &Bound<'_, PyAny>) -> PyResult<Value<'static>> {
    match obj.extract::<i64>() {
        Ok(i) => Ok(Value::Int(i)),
        Err(_) => {
            // `obj.str()` would honor a subclass override of `__str__` (a custom
            // `int` wrapper can return arbitrary text; an `IntEnum`'s repr leaks
            // through some paths), emitting that text in place of the digits and
            // producing invalid YAML/JSON. Reduce to a true base `int` first via
            // the `__index__`/`__int__` protocol (`int(obj)`), which yields the
            // genuine numeric value, then write that out: its formatter is the
            // real integer one, so the exact value is always serialized.
            // An exact `int` is that value already.
            if typeref::is_exact_int(obj) {
                return Ok(Value::BigInt(super::int_literal(obj)?.into()));
            }
            if crate::stack::on_grown_segment() {
                return Err(errors::too_deep_to_write());
            }

            let base = obj.py().get_type::<PyInt>().call1((obj,))?;
            Ok(Value::BigInt(super::int_literal(&base)?.into()))
        }
    }
}

fn seq_to_values<'a, 'py>(
    py: Python<'py>,
    iter: impl Iterator<Item = PyResult<Bound<'py, PyAny>>>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Vec<Value<'a>>> {
    // No presizing from `size_hint`: on a Python iterator that calls the
    // object's `__length_hint__`, which is user code the walk never ran before.
    let mut items = Vec::new();
    for item in iter {
        fallible::push(
            &mut items,
            python_to_value(py, arena.keep(item?), arena, ctx)?,
        )?;
    }
    Ok(items)
}

/// Convert an exact `list`, snapshotting its elements into owned handles before
/// converting any of them.
///
/// Converting an element can run arbitrary Python (a `default` callback, the
/// `tags` registry, or the `getattr`/`call` probes for datetime/enum/dataclass/
/// `__fspath__`/numpy types), which may mutate or free this very list. Walking
/// its raw storage across that reentrancy would read a shifted or freed slot, a
/// use-after-free. Materializing owned references up front makes the walk immune,
/// and keeping them in `arena` lets the converted strings borrow from them.
fn list_to_values<'a, 'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Vec<Value<'a>>> {
    let snapshot = arena.list(obj.cast::<PyList>()?);
    let mut items = fallible::with_capacity(snapshot.len())?;
    for item in snapshot.iter() {
        items.push(python_to_value(py, item, arena, ctx)?);
    }
    Ok(items)
}

/// Convert an exact `dict`, snapshotting its entries into owned handles first.
///
/// Like [`list_to_values`], converting an entry can run Python that mutates the
/// dict mid-walk, which `PyDict_Next` explicitly forbids; the snapshot makes the
/// conversion immune to that reentrancy.
fn dict_to_pairs<'a, 'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Vec<(Value<'a>, Value<'a>)>> {
    let snapshot = arena.dict(obj.cast::<PyDict>()?);
    let mut written_keys = WrittenKeys::for_dict(snapshot, ctx);
    let mut pairs = fallible::with_capacity(snapshot.len())?;
    for (key, val) in snapshot.iter() {
        let key = python_to_value(py, key, arena, ctx)?;
        if let Some(written_keys) = &mut written_keys {
            written_keys.add(&key)?;
        }
        pairs.push((key, python_to_value(py, val, arena, ctx)?));
    }
    Ok(pairs)
}

/// The keys of one mapping as they are written, to refuse a second one that is
/// written as an earlier one: it would hide that one when the output is read.
struct WrittenKeys<'a> {
    reading: Reading,
    signatures: KeySignatures<'a>,
    seen: SeenKeys,
}

impl<'a> WrittenKeys<'a> {
    /// The check for a `dict` with these `entries`, or `None` when it cannot
    /// have two such keys, which is nearly always: a plain `str` or number
    /// that differs from another is written differently too.
    ///
    /// Any other key can be written as its neighbor is: `Decimal("0.1")` as
    /// `0.1`, a `Path`, a `UUID` or an `Enum` as the string it holds.
    fn for_dict(
        entries: &[(Bound<'_, PyAny>, Bound<'_, PyAny>)],
        ctx: EncodeCtx<'_>,
    ) -> Option<Box<Self>> {
        let reading = ctx.unique_keys?;
        if entries.len() < 2
            || entries
                .iter()
                .all(|(key, _)| typeref::is_builtin_scalar(key))
        {
            return None;
        }

        // Boxed to keep the recursive frame of `dict_to_pairs` small.
        Some(Box::new(Self {
            reading,
            signatures: KeySignatures::default(),
            seen: SeenKeys::default(),
        }))
    }

    /// Add `key`, or fail when it is written as a key already there.
    fn add(&mut self, key: &Value<'a>) -> PyResult<()> {
        let signature = self.signature(key)?;
        self.seen.try_reserve(1).map_err(OutOfMemory::from)?;
        // A NaN equals no other, so a repeated one hides nothing.
        if self.seen.insert(signature) || holds_nan(key) {
            return Ok(());
        }

        Err(repeated_key_error(&value_key_text(key, self.reading)))
    }

    /// The signature of `key`, as it reads back once written.
    ///
    /// A custom tag is part of what is written, so `!a 1` is not `1`. A tag
    /// also decides what the scalar under it reads as: under a custom one that
    /// is its text, so `!a 1` is `!a "1"`.
    fn signature(&mut self, key: &Value<'a>) -> Result<KeySignature, OutOfMemory> {
        if let Value::Tagged(tag, inner) = key {
            if let Some((text, style)) = written_scalar(&inner.value) {
                let read = self.reading.schema.resolve(&text, style, Some(tag));
                let scalar = self
                    .signatures
                    .scalar(ScalarKey::of_resolved(read, KeyEquality::Python))?;
                if !is_custom_tag(tag) {
                    return Ok(scalar);
                }
                return self
                    .signatures
                    .collection(Collection::Tagged(tag.clone(), scalar));
            }
            // A standard tag changes nothing about a collection.
            if !is_custom_tag(tag) {
                return self.signature(&inner.value);
            }
        }

        self.signatures
            .value(key, HandledTags::All, KeyEquality::Python)
    }
}

/// The text a tagged scalar is written with, and whether that is quoted. `None`
/// for a collection.
fn written_scalar<'v>(value: &'v Value<'_>) -> Option<(Cow<'v, str>, ScalarStyle)> {
    let text = match value {
        // Only the tag is written.
        Value::Null => Cow::Borrowed(""),
        Value::Bool(value) => Cow::Borrowed(if *value { "true" } else { "false" }),
        Value::Int(value) => Cow::Owned(value.to_string()),
        Value::BigInt(text) | Value::PlainTimestamp(text) => Cow::Borrowed(text.as_ref()),
        Value::Float(value) => Cow::Owned(canonical_float(*value)),
        Value::String(text) => return Some((Cow::Borrowed(text), ScalarStyle::DoubleQuoted)),
        _ => return None,
    };
    Some((text, ScalarStyle::Plain))
}

/// Whether `value` is a NaN, or a collection or tagged value that holds one.
fn holds_nan(value: &Value<'_>) -> bool {
    crate::stack::guard(|| match value {
        Value::Float(number) => number.is_nan(),
        Value::Tagged(_, inner) => holds_nan(inner),
        Value::Sequence(items) => items.iter().any(holds_nan),
        Value::Mapping(pairs) => pairs
            .iter()
            .any(|(key, value)| holds_nan(key) || holds_nan(value)),
        _ => false,
    })
}

/// The error for a mapping with two keys that are written as `key`. One
/// constructor shared by the fast path and the represent lowering.
pub(crate) fn repeated_key_error(key: &str) -> PyErr {
    errors::encode_error(format!(
        "two keys of a mapping are written as the same key: {key}"
    ))
}

/// Convert a `datetime`/`date`/`time` to an ISO 8601 string, applying the
/// datetime formatting options. YAML 1.1 has a type for the first two but not
/// for a `time`, which stays a string there. Returns `None` when `obj` is not
/// datetime-like or when datetimes are being passed through to `default`.
pub(crate) fn datetime_to_value(
    obj: &Bound<'_, PyAny>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Option<Value<'static>>> {
    // `date`, `time`, and `datetime` all expose `isoformat`; absence of it means
    // this is not a datetime-like object, so let the caller keep dispatching.
    let Ok(iso_method) = obj.getattr("isoformat") else {
        return Ok(None);
    };
    if ctx.passthrough_datetime {
        return Ok(None);
    }
    let Ok(s) = iso_method.call0()?.extract::<String>() else {
        return Ok(None);
    };

    let text = format_datetime(&s, ctx);
    if ctx.plain_timestamps && crate::resolver::timestamp::parse(&text).is_some() {
        return Ok(Some(Value::PlainTimestamp(text.into())));
    }
    Ok(Some(Value::String(text.into())))
}

/// Apply `OPT_OMIT_MICROSECONDS` / `OPT_NAIVE_UTC` / `OPT_UTC_Z` to an ISO 8601
/// string produced by `datetime.isoformat()`.
fn format_datetime(s: &str, ctx: EncodeCtx<'_>) -> String {
    let (body, offset) = split_iso_offset(s);
    let mut body = body.to_owned();
    let mut offset = offset.to_owned();

    // A `datetime` uses a `T` date/time separator; `date`/`time` do not. The
    // naive-UTC offset only applies to a full datetime.
    let is_datetime = body.contains('T');

    if ctx.omit_microseconds {
        if let Some(dot) = body.find('.') {
            body.truncate(dot);
        }
    }
    if ctx.naive_utc && is_datetime && offset.is_empty() {
        offset = "+00:00".to_owned();
    }
    if ctx.utc_z && offset == "+00:00" {
        offset = "Z".to_owned();
    }

    body.push_str(&offset);
    body
}

/// Split a trailing UTC offset (`Z`, `+HH:MM`, or `-HH:MM`) off an ISO 8601
/// string, returning `(body, offset)` where `offset` is empty if there is none.
fn split_iso_offset(s: &str) -> (&str, &str) {
    if let Some(body) = s.strip_suffix('Z') {
        return (body, "Z");
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 6 {
        let tail = &bytes[bytes.len() - 6..];
        let signed = matches!(tail[0], b'+' | b'-');
        let shaped = tail[3] == b':'
            && tail[1].is_ascii_digit()
            && tail[2].is_ascii_digit()
            && tail[4].is_ascii_digit()
            && tail[5].is_ascii_digit();
        if signed && shaped {
            let split = s.len() - 6;
            return (&s[..split], &s[split..]);
        }
    }
    (s, "")
}

/// Handle the standard-library and numpy types, returning `None`
/// when `obj` is not one of them (so the caller falls back to `default`).
fn special_type_to_value<'a, 'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Option<Value<'a>>> {
    // datetime / date / time → ISO 8601 string (honoring the datetime options),
    // unless datetimes are passed through to `default`.
    if let Some(value) = datetime_to_value(obj, ctx)? {
        return Ok(Some(value));
    }

    let type_obj = obj.get_type();
    let type_name = type_obj.name()?.to_string();

    // Enum → its value (IntEnum/StrEnum are handled earlier as int/str).
    if is_enum(obj)? {
        let value = arena.keep(obj.getattr("value")?);
        return Ok(Some(python_to_value(py, value, arena, ctx)?));
    }

    // Dataclass instance → mapping of its fields (unless passed through).
    if !ctx.passthrough_dataclass
        && obj.hasattr("__dataclass_fields__")?
        && !obj.is_instance_of::<PyType>()
    {
        let fields = obj.getattr("__dataclass_fields__")?;
        let mut pairs = Vec::new();
        for key in fields.try_iter()? {
            let key = key?;
            let name: String = key.extract()?;
            let value = arena.keep(obj.getattr(name.as_str())?);
            pairs.push((
                Value::String(name.into()),
                python_to_value(py, value, arena, ctx)?,
            ));
        }
        return Ok(Some(Value::Mapping(pairs)));
    }

    // numpy arrays and scalars (opt-in).
    if ctx.serialize_numpy {
        if let Some(value) = numpy_to_value(py, obj, arena, ctx)? {
            return Ok(Some(value));
        }
    }

    // Decimal → number; UUID / Path / other str-able stdlib types → string.
    // Gate on the defining module as well as the name so a third-party class that
    // happens to be called `Decimal` or `UUID` is not coerced through this path.
    let type_module = || {
        type_obj
            .getattr("__module__")
            .and_then(|m| m.extract::<String>())
    };
    match type_name.as_str() {
        "Decimal" if type_module()? == "decimal" => {
            return decimal_to_value(py, obj);
        }
        "UUID" if type_module()? == "uuid" => {
            return Ok(Some(Value::String(obj.str()?.to_string().into())))
        }
        _ => {}
    }

    // os.PathLike (pathlib.Path and friends) → string path.
    if obj.hasattr("__fspath__")? {
        let path = obj.call_method0("__fspath__")?;
        if let Ok(s) = path.extract::<String>() {
            return Ok(Some(Value::String(s.into())));
        }
    }

    Ok(None)
}

/// Convert a `decimal.Decimal` to a `Value` without silently losing precision.
///
/// Extracting an `f64` would round a 30-digit integer or a high-precision
/// fraction down to a double. Instead:
/// - a non-finite Decimal (`NaN`/`Infinity`) keeps the `f64` path, so it renders
///   as `.nan`/`.inf` like any float;
/// - an integral Decimal becomes a `BigInt` of its exact digits (arbitrary
///   precision, re-reads as an `int`);
/// - a fractional Decimal that an `f64` captures exactly (its shortest repr
///   round-trips back to the same Decimal) becomes that `Float`, so a plain
///   `Decimal("3.14")` still emits as `3.14`;
/// - any other fractional Decimal keeps its exact digits as a string, so the
///   value is preserved in the output rather than rounded away.
fn decimal_to_value(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<Option<Value<'static>>> {
    // `is_finite` is false for NaN/Infinity; fall back to the float rendering.
    if !obj.call_method0("is_finite")?.extract::<bool>()? {
        let f = obj.extract::<f64>().unwrap_or(f64::NAN);
        return Ok(Some(Value::Float(f)));
    }
    // Fixed-point form (`format(d, "f")`) gives the exact digits with no
    // scientific `E` notation, so `Decimal("1E+29")` becomes `100...0`.
    let fixed: String = obj.call_method1("__format__", ("f",))?.extract()?;
    if !fixed.contains('.') {
        return Ok(Some(Value::BigInt(fixed.into())));
    }
    // Emit as a plain float when an f64 captures the value to full working
    // precision, i.e. the float's shortest repr round-trips back to the same
    // Decimal (`Decimal(repr(float(d))) == d`).
    if let Ok(f) = obj.extract::<f64>() {
        let repr = pyo3::types::PyFloat::new(py, f).repr()?;
        let round_tripped = obj.get_type().call1((repr,))?;
        if obj.eq(&round_tripped)? {
            return Ok(Some(Value::Float(f)));
        }
    }
    // Higher precision than an f64 can hold: keep the exact digits verbatim.
    Ok(Some(Value::String(fixed.into())))
}

/// Whether `obj` is an `enum.Enum` instance (detected via its metaclass).
pub(crate) fn is_enum(obj: &Bound<'_, PyAny>) -> PyResult<bool> {
    let metaclass = obj.get_type().get_type();
    let name = metaclass.name()?.to_string();
    Ok(name == "EnumType" || name == "EnumMeta")
}

/// The child object a numpy value decomposes to: an array's `tolist()` (a nested
/// list) or a scalar's `item()` (a Python scalar), or `None` when `obj` is not a
/// genuine numpy object (checked with `isinstance` against numpy's exported
/// `ndarray`/`generic`, so a look-alike from another module is not caught). The
/// represent path re-dispatches this child so its elements still reach the
/// callback, where the fast path would convert it straight to a `Value`.
pub(crate) fn numpy_child<'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let types = NUMPY_TYPES.get_or_init(py, || {
        let numpy = py.import("numpy").ok()?;
        let ndarray = numpy.getattr("ndarray").ok()?.unbind();
        let generic = numpy.getattr("generic").ok()?.unbind();
        Some((ndarray, generic))
    });
    let Some((ndarray, generic)) = types else {
        return Ok(None);
    };
    if !(obj.is_instance(ndarray.bind(py))? || obj.is_instance(generic.bind(py))?) {
        return Ok(None);
    }
    if let Ok(list) = obj.call_method0("tolist") {
        return Ok(Some(list));
    }
    if let Ok(item) = obj.call_method0("item") {
        return Ok(Some(item));
    }
    Ok(None)
}

/// Cached `numpy.ndarray` / `numpy.generic` types, resolved once. `None` means
/// numpy is not importable, so nothing can be a numpy object.
///
/// A `PyOnceLock`, not a `std::sync::OnceLock`: the initializer imports numpy,
/// which runs Python. A second thread blocked on a plain `OnceLock` stays
/// attached to the interpreter while it waits, so the importing thread can never
/// take the GIL back (or, on a free-threaded build, stop the world), and both
/// hang on concurrent first use. `PyOnceLock` detaches while it waits.
static NUMPY_TYPES: PyOnceLock<Option<(Py<PyAny>, Py<PyAny>)>> = PyOnceLock::new();

/// Convert a numpy array (`tolist`) or scalar (`item`), but only for genuine
/// numpy objects. Detection and decomposition live in [`numpy_child`], shared
/// with the represent path, so both classify numpy objects identically.
fn numpy_to_value<'a, 'py>(
    py: Python<'py>,
    obj: &Bound<'py, PyAny>,
    arena: &'a ObjectArena<'py>,
    ctx: EncodeCtx<'_>,
) -> PyResult<Option<Value<'a>>> {
    match numpy_child(py, obj)? {
        Some(child) => Ok(Some(python_to_value(py, arena.keep(child), arena, ctx)?)),
        None => Ok(None),
    }
}
