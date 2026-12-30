//! JSON serialization of the internal [`Value`] tree.
//!
//! JSON is the lossy subset of YAML, so this emitter applies a fixed projection:
//!
//! * tags are dropped (`Value::Tagged` emits its inner value);
//! * non-finite floats (`NaN`, `±Inf`) become `null`, since JSON has no literal
//!   for them (this matches orjson);
//! * a non-string scalar mapping key is stringified to its JSON scalar text
//!   (`1` -> `"1"`, `true` -> `"true"`, `null` -> `"null"`), matching the
//!   canonical projection the YAML test suite uses;
//! * a collection used as a mapping key has no JSON representation and is an
//!   error;
//! * two keys of one mapping that become the same JSON key (`1` and `"1"`) are
//!   an error: a reader of the output would keep only one of them.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;

use crate::decode::Value;
use crate::display::shown;
use crate::fallible::{self, OutOfMemory, Output};

/// Formatting options for JSON output.
#[derive(Clone, Copy, Default)]
pub struct JsonOptions {
    /// Spaces per indent level; `0` emits compact output (no spaces, no breaks).
    pub indent: usize,
    /// Sort object keys lexicographically by their JSON string form.
    pub sort_keys: bool,
}

/// Why a value tree has no JSON.
#[derive(Debug, PartialEq, Eq)]
pub enum JsonError {
    /// It holds something JSON cannot represent, like a collection used as a
    /// mapping key. The message says what.
    Unsupported(&'static str),
    /// Two keys of one mapping are written as this same JSON key. The key is
    /// kept as a message shows it, cut short: a copy of a huge one could fail
    /// for lack of memory.
    RepeatedKey(String),
    /// There was no memory left for it.
    OutOfMemory,
}

impl From<OutOfMemory> for JsonError {
    fn from(_: OutOfMemory) -> Self {
        Self::OutOfMemory
    }
}

/// Serialize a value tree to JSON bytes.
pub fn encode_json(value: &Value<'_>, options: &JsonOptions) -> Result<Vec<u8>, JsonError> {
    let mut out = Output::default();
    write_value(&mut out, value, options, 0)?;
    Ok(out.into_bytes()?)
}

fn write_value(
    out: &mut Output,
    value: &Value<'_>,
    options: &JsonOptions,
    depth: usize,
) -> Result<(), JsonError> {
    // Grow the native stack on demand so writing a deeply nested value cannot
    // overflow a small thread stack; the recursion re-enters here per level. See
    // [`crate::stack`].
    crate::stack::guard(|| write_value_inner(out, value, options, depth))
}

fn write_value_inner(
    out: &mut Output,
    value: &Value<'_>,
    options: &JsonOptions,
    depth: usize,
) -> Result<(), JsonError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::BigInt(s) => out.push_str(json_integer(s)?),
        Value::Float(f) => write_float(out, *f),
        Value::String(s) | Value::PlainTimestamp(s) => write_string(out, s),
        // A date/datetime has no JSON type; emit its ISO string.
        Value::Timestamp(ts) => write_string(out, &ts.to_iso()),
        Value::Sequence(items) => write_array(out, items, options, depth)?,
        Value::Mapping(pairs) => write_object(out, pairs, options, depth)?,
        // JSON has no tags; emit the value the tag wraps.
        Value::Tagged(_, inner) => write_value(out, inner, options, depth)?,
        // An alias is written out in full, like any other node.
        Value::Shared(shared) => write_value(out, shared.value(), options, depth)?,
    }
    Ok(())
}

/// How NaN and ±Infinity are written, which are not valid JSON.
const NON_FINITE: &str = "null";

fn write_float(out: &mut Output, value: f64) {
    if !value.is_finite() {
        out.push_str(NON_FINITE);
        return;
    }
    // Reuse the shared canonical spelling (the YAML path uses it too), so a large
    // or tiny magnitude emits in scientific notation (`1.0e+16`) rather than
    // Rust's default `{}`, which never uses exponents and would expand `1e100` to
    // 101 digits. The `.`/mantissa keeps it distinguishable from an integer, and
    // the special values are already handled above (so `.inf`/`.nan` never reach
    // here). The exponent form (`1.0e+16`) is valid JSON and parses back exactly.
    crate::emit_util::push_canonical_float(out, value);
}

fn write_array(
    out: &mut Output,
    items: &[Value<'_>],
    options: &JsonOptions,
    depth: usize,
) -> Result<(), JsonError> {
    if items.is_empty() {
        out.push_str("[]");
        return Ok(());
    }
    out.push(b'[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        newline_indent(out, options, depth + 1);
        write_value(out, item, options, depth + 1)?;
    }
    newline_indent(out, options, depth);
    out.push(b']');
    Ok(())
}

fn write_object(
    out: &mut Output,
    pairs: &[(Value<'_>, Value<'_>)],
    options: &JsonOptions,
    depth: usize,
) -> Result<(), JsonError> {
    if pairs.is_empty() {
        out.push_str("{}");
        return Ok(());
    }
    // Resolve every key to its JSON string first (this is where a collection key
    // is rejected), so sorting and emission work on plain strings.
    let mut entries = fallible::with_capacity(pairs.len())?;
    for (key, val) in pairs {
        entries.push((key_string(key)?, val));
    }
    if options.sort_keys {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if let Some(key) = repeated_key(&entries, options.sort_keys)? {
        return Err(JsonError::RepeatedKey(shown(key).into_owned()));
    }

    out.push(b'{');
    for (i, (key, val)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        newline_indent(out, options, depth + 1);
        write_string(out, key);
        out.push(b':');
        if options.indent > 0 {
            out.push(b' ');
        }
        write_value(out, val, options, depth + 1)?;
    }
    newline_indent(out, options, depth);
    out.push(b'}');
    Ok(())
}

/// Up to this many keys are compared with each other, which beats hashing them.
const FEW_KEYS: usize = 8;

/// A key string that two of `entries` share, if any. Keys that differ in
/// YAML can be one key in JSON: `1` and `"1"`, or `null` and `.nan`.
///
/// `sorted` says the entries are in the order of their keys, so that equal
/// ones are next to each other.
fn repeated_key<'k, V>(
    entries: &'k [(Cow<'_, str>, V)],
    sorted: bool,
) -> Result<Option<&'k str>, OutOfMemory> {
    if sorted {
        let repeated = entries.windows(2).find(|pair| pair[0].0 == pair[1].0);
        return Ok(repeated.map(|pair| &*pair[0].0));
    }

    if entries.len() <= FEW_KEYS {
        let repeated = entries.iter().enumerate().find(|(position, (key, _))| {
            entries[..*position]
                .iter()
                .any(|(earlier, _)| earlier == key)
        });
        return Ok(repeated.map(|(_, (key, _))| &**key));
    }

    let mut seen: HashSet<&str, ahash::RandomState> = HashSet::default();
    seen.try_reserve(entries.len()).map_err(|_| OutOfMemory)?;
    let repeated = entries.iter().find(|(key, _)| !seen.insert(key));
    Ok(repeated.map(|(key, _)| &**key))
}

/// The JSON object-key string for a mapping key. Scalars stringify to their JSON
/// scalar text; a collection key has no JSON form and is an error.
fn key_string<'a>(key: &'a Value<'_>) -> Result<Cow<'a, str>, JsonError> {
    match key {
        Value::Null => Ok("null".into()),
        Value::Bool(b) => Ok(b.to_string().into()),
        Value::Int(i) => Ok(i.to_string().into()),
        Value::BigInt(s) => Ok(json_integer(s)?.into()),
        Value::Float(f) if !f.is_finite() => Ok(NON_FINITE.into()),
        Value::Float(f) => Ok(crate::emit_util::canonical_float(*f).into()),
        Value::String(s) | Value::PlainTimestamp(s) => Ok(s.as_ref().into()),
        Value::Timestamp(ts) => Ok(ts.to_iso().into()),
        Value::Tagged(_, inner) => key_string(inner),
        Value::Shared(shared) => key_string(shared.value()),
        Value::Sequence(_) | Value::Mapping(_) => Err(JsonError::Unsupported(
            "a collection cannot be a JSON object key",
        )),
    }
}

/// Why an integer past Python's decimal digit limit cannot be written as JSON.
const TOO_LONG_FOR_DECIMAL: &str = "an integer this large has no JSON form: it exceeds \
    the limit for integer string conversion (sys.set_int_max_str_digits() raises it)";

/// A big integer as a JSON number. A decimal literal already is one. A hex one
/// only arrives when Python refused to write that many decimal digits
/// (`sys.get_int_max_str_digits()`), and JSON has no other way to spell it, so
/// it is refused here too, as `json.dumps` refuses it.
fn json_integer(literal: &str) -> Result<&str, JsonError> {
    if crate::resolver::bigint::is_decimal(literal) {
        return Ok(literal);
    }

    Err(JsonError::Unsupported(TOO_LONG_FOR_DECIMAL))
}

fn newline_indent(out: &mut Output, options: &JsonOptions, depth: usize) {
    if options.indent > 0 {
        out.push(b'\n');
        out.push_spaces(options.indent * depth);
    }
}

/// Write `value` as a quoted, escaped JSON string.
fn write_string(out: &mut Output, value: &str) {
    out.push(b'"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            // U+2028/U+2029 are valid in JSON but break JavaScript `eval`/JSONP;
            // escape them for parity with orjson and safe embedding in scripts.
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push_char(c),
        }
    }
    out.push(b'"');
}
