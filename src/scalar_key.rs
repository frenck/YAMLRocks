//! The identity of a scalar mapping key: the one answer to "are these two
//! scalar keys the same key", for every path that reads YAML into data.
//!
//! A mapping becomes a Python `dict`, so two keys are one key exactly when
//! their values compare equal in Python. `1`, `1.0` and `true` are one key
//! there, and so are `9223372036854775808.0` and the big integer it equals.
//! `1` and `"1"` stay two. [`ScalarKey`] folds those values into one form
//! when it is built, so equal keys are equal and hash alike as plain data.
//!
//! It follows Python with two known exceptions. A repeated `.nan` key is
//! the same key here, where Python keeps two NaNs apart. And a decimal big
//! integer longer than [`bigint::DECIMAL_IDENTITY_MAX_DIGITS`] digits only
//! equals another decimal spelling of itself (see
//! [`bigint::Identity::Decimal`]).
//!
//! The duplicate-key checks (on `loads` and on the composed tree), the merge
//! (`<<`) and a round-trip document's key lookups all build their scalar keys
//! here, so they cannot drift apart on what counts as the same key.
//!
//! A key under a custom tag a handler resolves is the one exception. The
//! handler runs on the value as written and may turn `[1]` and `[1.0]` into
//! two different keys, so under it keys compare by type and value
//! ([`KeyEquality::SameType`]), before any handler runs.

use std::borrow::Cow;

use crate::resolver::bigint::{self, Identity};
use crate::resolver::timestamp::Timestamp;
use crate::resolver::ResolvedValue;

/// How two scalar keys compare.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum KeyEquality {
    /// As a Python `dict` compares its keys: a bool, an int and a whole
    /// float that are equal numbers are one key, and so are two timestamps
    /// that name one moment with different offsets.
    #[default]
    Python,
    /// By type and value, for a key under a custom tag a handler resolves:
    /// the handler sees `true`, `1` and `1.0` as written, and may make them
    /// three keys. A timestamp keeps its offset for the same reason.
    SameType,
}

/// The identity of a scalar mapping key, or of a scalar inside a complex
/// one. Two keys are the same key exactly when their identities are equal.
///
/// Under [`KeyEquality::Python`] numbers fold into one form: a bool and a
/// whole float become the integer they equal, as [`ScalarKey::Int`] or
/// [`ScalarKey::BigInt`]. Under [`KeyEquality::SameType`] a bool stays a
/// [`ScalarKey::Bool`] and a float a [`ScalarKey::Float`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ScalarKey<'a> {
    /// A key that reads as `None`.
    Null,
    /// A bool kept apart from the integer it equals, only under
    /// [`KeyEquality::SameType`].
    Bool(bool),
    /// An integer that fits an `i64`.
    Int(i64),
    /// An integer outside the `i64` range, by its [`bigint::Identity`], which
    /// every spelling of it shares, up to the decimal length cutoff.
    BigInt(Identity),
    /// A float by its bits: one that is not a whole number, or any float
    /// under [`KeyEquality::SameType`], where `-0.0` and `0.0` stay apart. A
    /// NaN is equal to itself here, so a repeated `.nan` key still counts as
    /// a repeat.
    Float(u64),
    /// A key that reads as a string, borrowed where the reader allows.
    Str(Cow<'a, str>),
    /// A `datetime` with a timezone, by the moment it names (see
    /// [`Timestamp::instant`]).
    Instant(i64),
    /// Any other timestamp read as a `date` or `datetime`, by its ISO text. A
    /// `date` and a `datetime` are unequal in Python, and their texts differ
    /// too, as do those of a `datetime` with and without a timezone. Under
    /// [`KeyEquality::SameType`] this is every timestamp, offset included.
    Timestamp(String),
}

impl<'a> ScalarKey<'a> {
    /// Whether this is a NaN, which is one key here and never one in Python.
    pub(crate) fn is_nan(&self) -> bool {
        matches!(self, Self::Float(bits) if f64::from_bits(*bits).is_nan())
    }

    /// The identity of a bool.
    pub(crate) fn bool(value: bool, equality: KeyEquality) -> Self {
        match equality {
            // Python: `True == 1` and `False == 0`, with the same hash.
            KeyEquality::Python => Self::Int(i64::from(value)),
            KeyEquality::SameType => Self::Bool(value),
        }
    }

    /// The identity of a big integer literal (see [`bigint`]). The resolver
    /// can call `-9223372036854775808` big although it fits an `i64`, so one
    /// that fits is that integer.
    pub(crate) fn big_int(literal: &str) -> Self {
        match bigint::identity(literal) {
            Identity::Int(value) => Self::Int(value),
            identity => Self::BigInt(identity),
        }
    }

    /// The identity of a float.
    pub(crate) fn float(value: f64, equality: KeyEquality) -> Self {
        // Under a handled tag a float keeps all of its bits: the handler sees
        // `-0.0` and `0.0` as written, and can tell them apart.
        if equality == KeyEquality::SameType || !value.is_finite() || value.fract() != 0.0 {
            return Self::Float(value.to_bits());
        }

        // The `i64` range is [-2^63, 2^63), exactly representable at both ends.
        if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&value) {
            // A whole float in range converts exactly, and a negative zero is
            // the integer zero, as `-0.0 == 0` in Python.
            #[allow(clippy::cast_possible_truncation)]
            return Self::Int(value as i64);
        }

        // A whole float this large is an integer too, and equals the big
        // integer key with the same identity.
        Self::BigInt(Identity::Big(bigint::float_identity(value)))
    }

    /// The identity of a timestamp read as a `date` or `datetime`.
    pub(crate) fn timestamp(value: &Timestamp, equality: KeyEquality) -> Self {
        match (equality, value.instant()) {
            (KeyEquality::Python, Some(instant)) => Self::Instant(instant),
            _ => Self::Timestamp(value.to_iso()),
        }
    }

    /// The identity of a resolved scalar value.
    pub(crate) fn of_resolved(value: ResolvedValue, equality: KeyEquality) -> ScalarKey<'static> {
        match value {
            ResolvedValue::Null => ScalarKey::Null,
            ResolvedValue::Bool(value) => ScalarKey::bool(value, equality),
            ResolvedValue::Int(value) => ScalarKey::Int(value),
            ResolvedValue::BigInt(literal) => ScalarKey::big_int(&literal),
            ResolvedValue::Float(value) => ScalarKey::float(value, equality),
            ResolvedValue::String(text) => ScalarKey::Str(Cow::Owned(text)),
        }
    }

    /// The identity of the string `text`, owned.
    pub(crate) fn text(text: impl Into<String>) -> ScalarKey<'static> {
        ScalarKey::Str(Cow::Owned(text.into()))
    }

    /// This identity, owning whatever text it borrowed.
    pub(crate) fn into_owned(self) -> ScalarKey<'static> {
        match self {
            Self::Null => ScalarKey::Null,
            Self::Bool(value) => ScalarKey::Bool(value),
            Self::Int(value) => ScalarKey::Int(value),
            Self::BigInt(identity) => ScalarKey::BigInt(identity),
            Self::Float(bits) => ScalarKey::Float(bits),
            Self::Str(text) => ScalarKey::Str(Cow::Owned(text.into_owned())),
            Self::Instant(instant) => ScalarKey::Instant(instant),
            Self::Timestamp(iso) => ScalarKey::Timestamp(iso),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyEquality, ScalarKey};
    use crate::resolver::bigint::Identity;
    use crate::resolver::timestamp;

    const PYTHON: KeyEquality = KeyEquality::Python;
    const SAME_TYPE: KeyEquality = KeyEquality::SameType;

    #[test]
    fn numbers_fold_as_python_compares_them() {
        assert_eq!(ScalarKey::bool(true, PYTHON), ScalarKey::Int(1));
        assert_eq!(ScalarKey::float(1.0, PYTHON), ScalarKey::Int(1));
        assert_eq!(ScalarKey::float(-0.0, PYTHON), ScalarKey::Int(0));
        assert_eq!(ScalarKey::big_int("0x1"), ScalarKey::Int(1));
        assert_eq!(
            ScalarKey::float(1.5, PYTHON),
            ScalarKey::Float(1.5f64.to_bits())
        );
    }

    #[test]
    fn a_huge_whole_float_is_the_big_integer_it_equals() {
        let float = ScalarKey::float(9_223_372_036_854_775_808.0, PYTHON);
        assert_eq!(float, ScalarKey::big_int("9223372036854775808"));
        assert_eq!(
            float,
            ScalarKey::BigInt(Identity::Big("8000000000000000".into()))
        );
        assert_eq!(
            ScalarKey::float(-1e20, PYTHON),
            ScalarKey::big_int("-100000000000000000000")
        );
    }

    #[test]
    fn same_type_keeps_bools_and_floats_apart() {
        assert_ne!(ScalarKey::bool(true, SAME_TYPE), ScalarKey::Int(1));
        assert_ne!(ScalarKey::float(1.0, SAME_TYPE), ScalarKey::Int(1));
        assert_ne!(
            ScalarKey::float(9_223_372_036_854_775_808.0, SAME_TYPE),
            ScalarKey::big_int("9223372036854775808")
        );
        // The handler can tell the zeros apart, so they stay two keys.
        assert_ne!(
            ScalarKey::float(-0.0, SAME_TYPE),
            ScalarKey::float(0.0, SAME_TYPE)
        );
        assert_eq!(
            ScalarKey::float(1.5, SAME_TYPE),
            ScalarKey::float(1.5, SAME_TYPE)
        );
    }

    #[test]
    fn timestamps_compare_by_the_moment_they_name() {
        let key = |text: &str, equality| {
            let timestamp = timestamp::parse(text).expect("a timestamp");
            ScalarKey::timestamp(&timestamp, equality)
        };
        let (utc, offset) = ("2024-01-15T10:00:00Z", "2024-01-15T12:00:00+02:00");

        assert_eq!(key(utc, PYTHON), key(offset, PYTHON));
        assert_ne!(key(utc, PYTHON), key("2024-01-15T10:00:00", PYTHON));
        assert_ne!(
            key("2024-01-15", PYTHON),
            key("2024-01-15T00:00:00", PYTHON)
        );
        // A handler sees the offset, so it can tell the two apart.
        assert_ne!(key(utc, SAME_TYPE), key(offset, SAME_TYPE));
        assert_eq!(
            key(utc, SAME_TYPE),
            key("2024-01-15 10:00:00+00:00", SAME_TYPE)
        );
    }

    #[test]
    fn a_string_is_never_a_number() {
        assert_ne!(ScalarKey::text("1"), ScalarKey::Int(1));
        assert_eq!(ScalarKey::text("a"), ScalarKey::Str("a".into()));
    }
}
