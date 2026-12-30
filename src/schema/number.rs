//! How two numbers of a document order, exactly.
//!
//! A bound check that turns both sides into an `f64` first loses every integer
//! past 2^53: `9007199254740993` reads as `9007199254740992`, and passes a
//! `maximum` of that. So integers are compared as integers, however large, and
//! an integer against a float without rounding either of them.

use std::cmp::Ordering;

use crate::decode::Value;
use crate::resolver::bigint::{self, Identity};

/// A number of a document or a schema, in a form that compares exactly.
enum Number {
    /// An integer that fits an `i128`, which is nearly every one.
    Int(i128),
    /// An integer past the `i128` range: its sign, and its magnitude as hex
    /// digits without a leading zero.
    Huge { negative: bool, hex: String },
    /// A float within the `i128` range, or an infinite one. Also an integer
    /// whose decimal literal is too long to convert (see
    /// [`Identity::Decimal`]): that one orders as the float nearest to it,
    /// which is an infinity.
    Float(f64),
}

impl Number {
    /// The number `value` is. `None` when it is not a number, or is a NaN,
    /// which orders with nothing.
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Int(int) => Some(Self::Int(i128::from(*int))),
            Value::Float(float) if float.is_nan() => None,
            Value::Float(float) => Some(Self::of_float(*float)),
            Value::BigInt(literal) => Some(Self::of_literal(literal)),
            _ => None,
        }
    }

    /// A big integer literal. One that fits an `i128` is read as that.
    fn of_literal(literal: &str) -> Self {
        if let Some(int) = bigint::to_i128(literal) {
            return Self::Int(int);
        }

        match bigint::identity(literal) {
            Identity::Int(int) => Self::Int(i128::from(int)),
            Identity::Big(hex) => match hex.strip_prefix('-') {
                Some(magnitude) => Self::Huge {
                    negative: true,
                    hex: magnitude.to_owned(),
                },
                None => Self::Huge {
                    negative: false,
                    hex,
                },
            },
            Identity::Decimal(_) => Self::Float(bigint::to_f64(literal)),
        }
    }

    /// A float that is not a NaN. A whole one past the `i128` range is the
    /// integer it holds, so it compares exactly with another such integer.
    fn of_float(float: f64) -> Self {
        // An `i128` reaches one further below zero than above it.
        if float == -I128_RANGE {
            return Self::Int(i128::MIN);
        }

        let past_i128 = float.abs() >= I128_RANGE;
        if past_i128 && float.is_finite() {
            let identity = bigint::float_identity(float);
            return Self::Huge {
                negative: float < 0.0,
                hex: identity.trim_start_matches('-').to_owned(),
            };
        }
        Self::Float(float)
    }
}

/// 2^127, the first positive number an `i128` cannot hold. Every float from
/// there on is a whole number.
const I128_RANGE: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;

/// How `value` orders against `bound`, exactly. `None` when one of them is
/// not a number or is a NaN, which is neither below nor above anything.
pub(super) fn compare(value: &Value, bound: &Value) -> Option<Ordering> {
    let ordering = match (Number::of(value)?, Number::of(bound)?) {
        (Number::Int(a), Number::Int(b)) => a.cmp(&b),
        (Number::Float(a), Number::Float(b)) => a.partial_cmp(&b)?,
        (Number::Int(int), Number::Float(float)) => int_against_float(int, float),
        (Number::Float(float), Number::Int(int)) => int_against_float(int, float).reverse(),

        (
            Number::Huge {
                negative: a_negative,
                hex: a,
            },
            Number::Huge {
                negative: b_negative,
                hex: b,
            },
        ) => match (a_negative, b_negative) {
            (false, false) => magnitudes(&a, &b),
            (true, true) => magnitudes(&b, &a),
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
        },

        // Past the `i128` range, so further from zero than the other side. An
        // infinite float is the one thing further still.
        (Number::Huge { .. }, Number::Float(float)) if float.is_infinite() => {
            against_infinity(float)
        }
        (Number::Float(float), Number::Huge { .. }) if float.is_infinite() => {
            against_infinity(float).reverse()
        }
        (Number::Huge { negative, .. }, Number::Int(_) | Number::Float(_)) => by_sign(negative),
        (Number::Int(_) | Number::Float(_), Number::Huge { negative, .. }) => {
            by_sign(negative).reverse()
        }
    };
    Some(ordering)
}

/// How an integer orders against a float below the `i128` range, or an
/// infinite one, without rounding the integer to a float.
fn int_against_float(int: i128, float: f64) -> Ordering {
    if float.is_infinite() {
        return against_infinity(float);
    }

    // The whole part of the float fits an `i128` exactly, and the rest decides
    // between an integer and a float just past it (`5` and `5.5`).
    let whole = float.trunc();
    #[allow(clippy::cast_possible_truncation)]
    let ordering = int.cmp(&(whole as i128));
    ordering.then_with(|| 0.0.partial_cmp(&(float - whole)).unwrap_or(Ordering::Equal))
}

/// How two magnitudes in hex without leading zeros order.
fn magnitudes(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// How a number past the `i128` range orders against one within it.
fn by_sign(negative: bool) -> Ordering {
    if negative {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// How a finite number orders against an infinite float.
fn against_infinity(infinity: f64) -> Ordering {
    if infinity > 0.0 {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(literal: &str) -> Value<'static> {
        match literal.parse::<i64>() {
            Ok(value) => Value::Int(value),
            Err(_) => Value::BigInt(literal.to_owned().into()),
        }
    }

    fn ordered(a: &Value, b: &Value) -> Option<Ordering> {
        let ordering = compare(a, b);
        assert_eq!(compare(b, a), ordering.map(Ordering::reverse));
        ordering
    }

    #[test]
    fn integers_past_two_to_the_53_compare_exactly() {
        let below = int("9007199254740992");
        let above = int("9007199254740993");
        assert_eq!(ordered(&above, &below), Some(Ordering::Greater));
        assert_eq!(ordered(&above, &above), Some(Ordering::Equal));
        assert_eq!(
            ordered(&above, &Value::Float(9_007_199_254_740_992.0)),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn integers_past_the_i64_and_i128_range_compare_exactly() {
        let two_to_64 = int("18446744073709551616");
        let one_more = int("18446744073709551617");
        assert_eq!(ordered(&one_more, &two_to_64), Some(Ordering::Greater));

        let huge = int(&format!("1{}", "0".repeat(50)));
        let huger = int(&format!("1{}1", "0".repeat(49)));
        assert_eq!(ordered(&huger, &huge), Some(Ordering::Greater));
        assert_eq!(ordered(&huge, &Value::Float(1e50)), Some(Ordering::Less));
        assert_eq!(ordered(&huge, &one_more), Some(Ordering::Greater));
        assert_eq!(
            ordered(&int(&format!("-1{}", "0".repeat(50))), &huge),
            Some(Ordering::Less)
        );
        assert_eq!(
            ordered(&int("0x10000000000000000000000000000000000000000"), &huge),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn the_edges_of_the_i128_range_compare_exactly() {
        let lowest = int("-170141183460469231731687303715884105728");
        let below = int("-170141183460469231731687303715884105729");
        let lowest_float = Value::Float(-I128_RANGE);
        assert_eq!(ordered(&lowest, &lowest_float), Some(Ordering::Equal));
        assert_eq!(ordered(&below, &lowest_float), Some(Ordering::Less));
        assert_eq!(ordered(&int("0"), &lowest_float), Some(Ordering::Greater));

        let highest = int("170141183460469231731687303715884105727");
        let above = int("170141183460469231731687303715884105728");
        let above_float = Value::Float(I128_RANGE);
        assert_eq!(ordered(&highest, &above_float), Some(Ordering::Less));
        assert_eq!(ordered(&above, &above_float), Some(Ordering::Equal));
    }

    #[test]
    fn an_integer_and_a_float_compare_without_rounding() {
        assert_eq!(ordered(&int("5"), &Value::Float(5.5)), Some(Ordering::Less));
        assert_eq!(
            ordered(&int("-5"), &Value::Float(-5.5)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            ordered(&int("5"), &Value::Float(5.0)),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn an_infinity_is_past_every_integer() {
        let huge = int(&format!("1{}", "0".repeat(400)));
        assert_eq!(
            ordered(&huge, &Value::Float(f64::INFINITY)),
            Some(Ordering::Less)
        );
        assert_eq!(
            ordered(&huge, &Value::Float(f64::NEG_INFINITY)),
            Some(Ordering::Greater)
        );
        assert_eq!(
            ordered(&int("1"), &Value::Float(f64::INFINITY)),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn a_nan_orders_with_nothing() {
        assert_eq!(ordered(&Value::Float(f64::NAN), &int("0")), None);
        assert_eq!(
            ordered(&Value::Float(f64::NAN), &Value::Float(f64::NAN)),
            None
        );
        assert_eq!(ordered(&Value::String("1".into()), &int("0")), None);
    }
}
