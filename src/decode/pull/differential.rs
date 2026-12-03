//! The pull decoder held against the old decoder.
//!
//! Nothing here is on a load path. It serves the fuzz target and the tests:
//! for any input and any options `loads` passes, both decoders must accept it
//! and build the same documents and warnings, or reject it with the same
//! error (kind, message, line and column). The one exception is a construct
//! no YAML allows that only the pull parser rejects, which is
//! [`Comparison::Stricter`] (see [`is_stricter`]).
//!
//! The values compare exactly: a float by its bits (so `.nan` equals `.nan`
//! and `-0.0` does not equal `0.0`), keys in order, merge keys after their
//! post-pass, tags as resolved. The value tree has no shared nodes, an alias
//! is a copy, so there is no sharing to compare.

use crate::parser::pull::is_stricter;
use crate::resolver::Schema;

use super::super::{DecodeError, DecodeErrorKind, Value, WarnOptions};

/// The options `loads` and `loads_all` pass to the decoder, as one value.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DecodeOptions {
    pub schema: Schema,
    pub duplicate_keys_error: bool,
    pub reject_complex_keys: bool,
    pub resolve_timestamps: bool,
    pub single_document: bool,
    pub warn: WarnOptions,
}

/// The schemas a decode can run under.
const SCHEMAS: [Schema; 3] = [Schema::Yaml12, Schema::Yaml11, Schema::Yaml11PyYaml];

/// How many option combinations [`option_matrix`] holds: every schema with
/// every combination of the six switches.
const MATRIX_SIZE: usize = SCHEMAS.len() << 6;

/// Every combination of decode options: each schema with each setting of
/// the duplicate-key error and warning, the complex-key check, timestamps,
/// the single-document rule and the 1.1 warning. The decoder takes them as
/// independent switches, so every combination counts, including those no
/// caller sends today (a duplicate-key error and warning together, or the
/// 1.1 warning under 1.2).
#[cfg(test)]
pub(crate) fn option_matrix() -> impl Iterator<Item = DecodeOptions> {
    (0..MATRIX_SIZE).map(options_at)
}

/// The combination at `index` in [`option_matrix`].
pub(crate) fn options_at(index: usize) -> DecodeOptions {
    let index = index % MATRIX_SIZE;
    let switch = |bit: usize| index & (1 << bit) != 0;

    DecodeOptions {
        schema: SCHEMAS[index >> 6],
        duplicate_keys_error: switch(0),
        reject_complex_keys: switch(1),
        resolve_timestamps: switch(2),
        single_document: switch(3),
        warn: WarnOptions {
            duplicate_keys: switch(4),
            yaml_1_1: switch(5),
        },
    }
}

/// How the two decoders compare on one input under one set of options.
#[derive(Debug)]
pub(crate) enum Comparison {
    /// Both accept it, with the same documents and warnings.
    BothAccept,
    /// Both reject it, with the same error.
    BothReject,
    /// Only the pull decoder rejects it, for a construct only the pull
    /// parser rejects, and the old decoder accepts the input or rejects it
    /// further on.
    Stricter,
    /// A difference, described.
    Differ(String),
}

/// Decode `input` with both decoders under `options`, and say how the two
/// compare.
pub(crate) fn compare_with_decoder(input: &str, options: DecodeOptions) -> Comparison {
    let today = decode(super::super::decode_collecting, input, options);
    let pulled = decode(super::decode_collecting, input, options);

    let comparison = match (&pulled, &today) {
        (Ok(pulled), Ok(today)) => compare_output(pulled, today),
        // The same error is never a stricter one, so settle it first and skip
        // the re-decode `only_stricter` may do.
        (Err(pulled), Err(today)) if same_error(pulled, today) => Comparison::BothReject,
        (Err(pulled), today) if only_stricter(input, options, pulled, today.as_ref().err()) => {
            Comparison::Stricter
        }
        (Err(pulled), Err(today)) => Comparison::Differ(format!(
            "both reject, differently\n  pull:  {}\n  today: {}",
            describe(pulled),
            describe(today)
        )),
        (Err(pulled), Ok(_)) => Comparison::Differ(format!(
            "only the pull decoder rejects it: {}",
            describe(pulled)
        )),
        (Ok(_), Err(today)) => Comparison::Differ(format!(
            "only the old decoder rejects it: {}",
            describe(today)
        )),
    };

    for (documents, _) in [pulled, today].into_iter().flatten() {
        // An alias can nest a document deeper than the parser's depth cap,
        // so drop it without recursing.
        documents
            .into_iter()
            .for_each(crate::stack::drop_value_tree);
    }

    match comparison {
        Comparison::Differ(difference) => Comparison::Differ(format!(
            "{difference}\n  input:   {input:?}\n  options: {options:?}"
        )),
        other => other,
    }
}

/// Whether `pulled` is the pull parser rejecting a construct the old decoder
/// reads past ([`is_stricter`]), given `today`, the old decoder's error if it has one.
///
/// The old decoder checks a key for duplicates and for being a collection
/// only once its value is read, and reports the problem where the key
/// starts. So when the construct sits in that value, the old decoder reads
/// past it and reports the key, earlier in the input than the construct.
/// That is the same construct, so it counts: the decoder must then read past
/// it without those checks too.
fn only_stricter(
    input: &str,
    options: DecodeOptions,
    pulled: &DecodeError,
    today: Option<&DecodeError>,
) -> bool {
    if is_stricter(&pulled.message, pulled.span, today) {
        return true;
    }

    // A single-document load whose scan fails reports a second document,
    // found by reading what scanned cleanly. The old decoder reads past the
    // construct to get there; the pull decoder stops at it, and reports the
    // scanner error instead.
    if let Some(today) = today.filter(|today| today.kind == DecodeErrorKind::ExtraDocument) {
        return super::extra_document_check(input, options.schema).is_some_and(|stopped| {
            is_stricter(&stopped.message, stopped.span, None)
                && (stopped.span.line, stopped.span.column) < (today.span.line, today.span.column)
        });
    }

    let checked_key = today.is_some_and(|today| {
        matches!(
            today.kind,
            DecodeErrorKind::DuplicateKey | DecodeErrorKind::ComplexKey
        )
    });
    if !checked_key {
        return false;
    }

    let without_key_checks = DecodeOptions {
        duplicate_keys_error: false,
        reject_complex_keys: false,
        ..options
    };
    let today = decode(super::super::decode_collecting, input, without_key_checks);
    let stricter = is_stricter(&pulled.message, pulled.span, today.as_ref().err());

    // Without the key checks, the old decoder may accept a document nested
    // as deep as the depth cap, so drop it without recursing.
    if let Ok((documents, _)) = today {
        documents
            .into_iter()
            .for_each(crate::stack::drop_value_tree);
    }

    stricter
}

/// What a decoder makes of an input: its documents and warnings, or its error.
type Decoded<'input> = Result<(Vec<Value<'input>>, Vec<String>), DecodeError>;

/// The signature both decoders' entry points share.
type DecodeFn =
    for<'input> fn(&'input str, Schema, bool, bool, bool, bool, WarnOptions) -> Decoded<'input>;

fn decode(decoder: DecodeFn, input: &str, options: DecodeOptions) -> Decoded<'_> {
    decoder(
        input,
        options.schema,
        options.duplicate_keys_error,
        options.reject_complex_keys,
        options.resolve_timestamps,
        options.single_document,
        options.warn,
    )
}

fn compare_output(
    (pulled, pulled_warnings): &(Vec<Value<'_>>, Vec<String>),
    (today, today_warnings): &(Vec<Value<'_>>, Vec<String>),
) -> Comparison {
    if pulled.len() != today.len() {
        return Comparison::Differ(format!(
            "both accept, with {} document(s) from the pull decoder and {} from today's",
            pulled.len(),
            today.len()
        ));
    }

    for (index, (pulled, today)) in pulled.iter().zip(today).enumerate() {
        if let Some(difference) = first_difference(pulled, today, &format!("document {index}")) {
            return Comparison::Differ(format!("both accept, different data: {difference}"));
        }
    }

    if pulled_warnings != today_warnings {
        return Comparison::Differ(format!(
            "both accept, different warnings\n  pull:  {pulled_warnings:?}\n  today: {today_warnings:?}"
        ));
    }
    Comparison::BothAccept
}

/// Where two value trees first differ, described with its path from `path`,
/// or `None` when they are the same.
fn first_difference(pulled: &Value<'_>, today: &Value<'_>, path: &str) -> Option<String> {
    // An alias can nest a tree deeper than the parser's depth cap, so grow
    // the stack on demand, as the decoders do.
    crate::stack::guard(|| match (pulled, today) {
        (Value::Sequence(pulled_items), Value::Sequence(today_items))
            if pulled_items.len() == today_items.len() =>
        {
            pulled_items
                .iter()
                .zip(today_items)
                .enumerate()
                .find_map(|(index, (pulled, today))| {
                    first_difference(pulled, today, &format!("{path}[{index}]"))
                })
        }
        (Value::Mapping(pulled_pairs), Value::Mapping(today_pairs))
            if pulled_pairs.len() == today_pairs.len() =>
        {
            pulled_pairs.iter().zip(today_pairs).enumerate().find_map(
                |(index, ((pulled_key, pulled_value), (today_key, today_value)))| {
                    first_difference(pulled_key, today_key, &format!("{path}.key{index}")).or_else(
                        || {
                            first_difference(
                                pulled_value,
                                today_value,
                                &format!("{path}.value{index}"),
                            )
                        },
                    )
                },
            )
        }
        (Value::Tagged(pulled_tag, pulled_inner), Value::Tagged(today_tag, today_inner))
            if pulled_tag == today_tag =>
        {
            first_difference(pulled_inner, today_inner, &format!("{path}<{pulled_tag}>"))
        }
        (Value::Float(pulled_float), Value::Float(today_float))
            if pulled_float.to_bits() == today_float.to_bits() =>
        {
            None
        }
        (Value::Float(_), Value::Float(_)) => Some(leaf_difference(path, pulled, today)),
        (
            Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::String(_)
            | Value::Timestamp(_),
            _,
        ) if pulled == today => None,
        _ => Some(leaf_difference(path, pulled, today)),
    })
}

/// Two differing values at `path`, each shown at its top level only: a
/// collection can be an alias expansion of millions of nodes.
fn leaf_difference(path: &str, pulled: &Value<'_>, today: &Value<'_>) -> String {
    format!(
        "at {path}\n  pull:  {}\n  today: {}",
        outline(pulled),
        outline(today)
    )
}

fn outline(value: &Value<'_>) -> String {
    match value {
        Value::Sequence(items) => format!("a sequence of {} item(s)", items.len()),
        Value::Mapping(pairs) => format!("a mapping of {} pair(s)", pairs.len()),
        Value::Tagged(tag, _) => format!("a value tagged {tag}"),
        leaf => format!("{leaf:?}"),
    }
}

fn same_error(pulled: &DecodeError, today: &DecodeError) -> bool {
    pulled.kind == today.kind
        && pulled.message == today.message
        && (pulled.span.line, pulled.span.column) == (today.span.line, today.span.column)
}

fn describe(error: &DecodeError) -> String {
    format!("{error} ({:?})", error.kind)
}

#[cfg(test)]
mod tests {
    use super::{compare_output, first_difference, Comparison};
    use crate::decode::Value;

    fn s(text: &str) -> Value<'static> {
        Value::String(text.to_owned().into())
    }

    #[test]
    fn floats_compare_by_their_bits() {
        let nan = Value::Float(f64::NAN);
        assert_eq!(first_difference(&nan, &nan.clone(), "x"), None);
        assert!(first_difference(&Value::Float(0.0), &Value::Float(-0.0), "x").is_some());
        assert!(first_difference(&Value::Float(1.0), &Value::Int(1), "x").is_some());
    }

    #[test]
    fn a_difference_anywhere_is_found_and_located() {
        let pairs = |first: &str, second: &str| {
            Value::Sequence(vec![Value::Mapping(vec![
                (s(first), Value::Null),
                (s(second), Value::Null),
            ])])
        };
        assert_eq!(
            first_difference(&pairs("a", "b"), &pairs("a", "b"), "d"),
            None
        );

        let swapped = first_difference(&pairs("a", "b"), &pairs("b", "a"), "d").unwrap();
        assert!(swapped.starts_with("at d[0].key0"), "{swapped}");

        let tagged = |tag: &str| Value::Tagged(tag.to_owned(), Box::new(s("x")));
        assert!(first_difference(&tagged("!a"), &tagged("!b"), "d").is_some());
        assert!(first_difference(&tagged("!a"), &s("x"), "d").is_some());

        let short = Value::Sequence(vec![s("x")]);
        let long = Value::Sequence(vec![s("x"), s("y")]);
        assert!(first_difference(&short, &long, "d").is_some());
    }

    #[test]
    fn documents_and_warnings_count_too() {
        let one = (vec![Value::Null], Vec::new());
        let two = (vec![Value::Null, Value::Null], Vec::new());
        let warned = (vec![Value::Null], vec!["a warning".to_owned()]);

        assert!(matches!(compare_output(&one, &one), Comparison::BothAccept));
        assert!(matches!(compare_output(&one, &two), Comparison::Differ(_)));
        assert!(matches!(
            compare_output(&one, &warned),
            Comparison::Differ(_)
        ));
    }
}
