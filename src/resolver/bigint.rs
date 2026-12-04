//! Integers too large for an `i64`, carried as their literal text.
//!
//! A big integer travels through the crate as a *literal*: an optional `-`,
//! then either decimal digits without a leading zero, or a `0x`, `0o` or `0b`
//! prefix (either case) and digits in that base. No `+`, no underscores. That
//! is exactly what Python's `int(literal, 0)` reads, so the digits can stay in
//! the radix they were written in.
//!
//! Keeping the radix is the point. Turning `0xffff...` into decimal text costs
//! time quadratic in its length, and Python then refuses decimal text longer
//! than `sys.get_int_max_str_digits()`. Reading hex, octal or binary digits is
//! linear and has no such limit, in Rust and in Python alike.
//!
//! Where two spellings of one number must compare equal (mapping key identity,
//! duplicate detection), [`identity`] reads the literal as hex, the radix every
//! literal reaches cheaply: a power-of-two radix by regrouping bits, decimal by
//! a limb-wise multiply. That multiply is quadratic too, so it is bounded: past
//! [`DECIMAL_IDENTITY_MAX_DIGITS`] a decimal literal keeps its own digits as its
//! identity (see [`Identity::Decimal`]).

/// Rewrite the text of a scalar the resolver classified as a big integer into
/// its literal form, or `None` when the text already is one (the common case
/// for a plain decimal, which then needs no copy).
///
/// The input is a valid integer literal under one of the schemas: an optional
/// sign, YAML 1.1 underscore separators anywhere, and a C-style octal `0777`
/// that YAML 1.1 reads as base 8, which becomes `0o777` here.
pub(crate) fn normalized(value: &str) -> Option<String> {
    let (negative, rest) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let c_style_octal = c_style_octal_body(rest).is_some();
    if !value.starts_with('+') && !value.contains('_') && !c_style_octal {
        return None;
    }

    let mut literal = String::with_capacity(value.len() + 1);
    if negative {
        literal.push('-');
    }

    let digits: String = rest.chars().filter(|&c| c != '_').collect();
    match c_style_octal_body(&digits) {
        Some(body) => {
            literal.push_str("0o");
            literal.push_str(body);
        }
        None => literal.push_str(&digits),
    }
    Some(literal)
}

/// [`normalized`], always as an owned literal.
pub(crate) fn literal(value: &str) -> String {
    normalized(value).unwrap_or_else(|| value.to_owned())
}

/// The octal digits of a C-style octal (`0777`, separators allowed), or `None`
/// for anything else. A leading zero followed by more digits is only ever a big
/// integer under YAML 1.1, which reads it as base 8.
fn c_style_octal_body(unsigned: &str) -> Option<&str> {
    let body = unsigned.strip_prefix('0')?;
    body.bytes()
        .find(|&b| b != b'_')
        .is_some_and(|b| b.is_ascii_digit())
        .then_some(body)
}

/// Split a literal into its sign, radix, and digits (prefix removed).
fn parts(literal: &str) -> (bool, u32, &str) {
    let (negative, unsigned) = match literal.strip_prefix('-') {
        Some(unsigned) => (true, unsigned),
        None => (false, literal),
    };

    let bytes = unsigned.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => Some(16),
            b'o' | b'O' => Some(8),
            b'b' | b'B' => Some(2),
            _ => None,
        };
        if let Some(radix) = radix {
            return (negative, radix, &unsigned[2..]);
        }
    }
    (negative, 10, unsigned)
}

/// Whether a literal is written in decimal.
pub(crate) fn is_decimal(literal: &str) -> bool {
    parts(literal).1 == 10
}

/// Whether a literal is written in binary, which YAML 1.2 cannot read.
pub(crate) fn is_binary(literal: &str) -> bool {
    parts(literal).1 == 2
}

/// The literal as hex (`0xff`, `-0x1f`): the spelling YAML 1.2 reads for a
/// binary literal, which it has no syntax for.
pub(crate) fn to_hex_literal(literal: &str) -> String {
    let (negative, radix, digits) = parts(literal);
    let sign = if negative { "-" } else { "" };
    format!("{sign}0x{}", hex_magnitude(radix, digits))
}

/// The value as an `i128`, when it fits. Exact, for the checks a float would
/// round (a JSON Schema `multipleOf`).
pub(crate) fn to_i128(literal: &str) -> Option<i128> {
    let (negative, radix, digits) = parts(literal);

    // Parsing stops at the first digit that overflows, so a huge literal
    // fails fast instead of being read in full.
    let magnitude = u128::from_str_radix(digits, radix).ok()?;
    if negative {
        0i128.checked_sub_unsigned(magnitude)
    } else {
        i128::try_from(magnitude).ok()
    }
}

/// The value as an `i64`, when it fits. The resolver can call a value big
/// that an `i64` holds after all (`-9223372036854775808`, `-0x8000000000000000`:
/// the magnitude overflows before the sign applies).
pub(crate) fn to_i64(literal: &str) -> Option<i64> {
    to_i128(literal).and_then(|value| i64::try_from(value).ok())
}

/// The value as the nearest `f64` (infinite past its range), for ordering and
/// for bound checks that are lossy by nature.
pub(crate) fn to_f64(literal: &str) -> f64 {
    let (negative, radix, digits) = parts(literal);
    if radix == 10 {
        // The standard parse rounds correctly at any length.
        return literal.parse::<f64>().unwrap_or(f64::NAN);
    }

    let hex = hex_magnitude(radix, digits);
    let magnitude = if hex.len() <= 16 {
        u64::from_str_radix(&hex, 16).map_or(f64::NAN, |value| value as f64)
    } else {
        // The top 64 bits carry far more than the 53 an `f64` keeps. Folding
        // every lower bit into the lowest one (a sticky bit) lets the `u64`
        // conversion round to nearest exactly as the full value would.
        let (top, rest) = hex.split_at(16);
        let mut bits = u64::from_str_radix(top, 16).unwrap_or(0);
        if rest.bytes().any(|b| b != b'0') {
            bits |= 1;
        }
        let shift = i32::try_from(rest.len() * 4).unwrap_or(i32::MAX).min(2048);
        bits as f64 * 2f64.powi(shift)
    };
    if negative {
        -magnitude
    } else {
        magnitude
    }
}

/// The longest decimal literal [`identity`] converts to hex. Python's own
/// default for `sys.get_int_max_str_digits()`: past it, Python refuses to read
/// the decimal at all unless the limit is raised, and the conversion here
/// would cost quadratic time on input that cannot load anyway.
pub(crate) const DECIMAL_IDENTITY_MAX_DIGITS: usize = 4300;

/// The most bits an integer can have and still be sure to write in at most
/// [`DECIMAL_IDENTITY_MAX_DIGITS`] decimal digits: below `10^(digits - 1)`.
/// An `int` this small looks a key up by its hex identity; a larger one is
/// compared with `==` instead, as it may equal a [`Identity::Decimal`] key.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) const HEX_IDENTITY_MAX_BITS: u64 =
    ((DECIMAL_IDENTITY_MAX_DIGITS - 1) as f64 * std::f64::consts::LOG2_10) as u64;

/// What a big integer literal equals, for comparing two spellings.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Identity {
    /// The value fits an `i64` after all, and equals that integer.
    Int(i64),
    /// A value past `i64`, as Python's `format(value, "x")` writes it: an
    /// optional `-`, then lowercase hex digits with no prefix or leading zero.
    Big(String),
    /// A decimal literal longer than [`DECIMAL_IDENTITY_MAX_DIGITS`], by its
    /// text. It equals another spelling of itself in decimal only: telling
    /// whether it equals a hex literal would take the quadratic conversion.
    /// Python refuses such a literal by default, so only a raised
    /// `sys.get_int_max_str_digits()` can tell the two apart.
    Decimal(String),
}

impl std::fmt::Display for Identity {
    /// A tag that never collides between the kinds: `12`, `x-1f`, `d999...`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Identity::Int(value) => write!(formatter, "{value}"),
            Identity::Big(hex) => write!(formatter, "x{hex}"),
            Identity::Decimal(digits) => write!(formatter, "d{digits}"),
        }
    }
}

/// The identity of a literal. Linear in its length for a power-of-two radix;
/// a decimal one costs a multiply per limb per 19 digits, bounded by
/// [`DECIMAL_IDENTITY_MAX_DIGITS`].
pub(crate) fn identity(literal: &str) -> Identity {
    if let Some(value) = to_i64(literal) {
        return Identity::Int(value);
    }

    let (negative, radix, digits) = parts(literal);
    if radix == 10 && digits.len() > DECIMAL_IDENTITY_MAX_DIGITS {
        return Identity::Decimal(literal.to_owned());
    }

    let hex = hex_magnitude(radix, digits);
    Identity::Big(if negative { format!("-{hex}") } else { hex })
}

/// The identity of a whole float past the `i64` range, so a float key equals
/// the integer it holds (`1e20` and `100000000000000000000`).
pub(crate) fn float_identity(value: f64) -> String {
    // A whole float this large is `mantissa * 2^exponent` with an exponent of
    // at least 11, so it is exact in hex: the mantissa shifted by the part of
    // the exponent a hex digit cannot hold, then one zero per four bits.
    let bits = value.to_bits();
    let biased_exponent = i64::try_from((bits >> 52) & 0x7ff).unwrap_or(0);
    let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
    let exponent = usize::try_from(biased_exponent - 1075).unwrap_or(0);

    let sign = if value < 0.0 { "-" } else { "" };
    let zeros = "0".repeat(exponent / 4);
    format!("{sign}{:x}{zeros}", mantissa << (exponent % 4))
}

/// The magnitude of `digits` in `radix` as lowercase hex without leading
/// zeros (`0` for zero).
fn hex_magnitude(radix: u32, digits: &str) -> String {
    let hex = match radix {
        16 => digits.to_ascii_lowercase(),
        10 => decimal_to_hex(digits),
        _ => power_of_two_to_hex(radix, digits),
    };

    match hex.trim_start_matches('0') {
        "" => "0".to_owned(),
        trimmed if trimmed.len() == hex.len() => hex,
        trimmed => trimmed.to_owned(),
    }
}

/// Regroup octal or binary digits into hex digits: each input digit is a fixed
/// number of bits, so this walks the digits once, from the least significant.
fn power_of_two_to_hex(radix: u32, digits: &str) -> String {
    let bits_per_digit = radix.trailing_zeros();
    let mut nibbles = Vec::with_capacity(digits.len() * bits_per_digit as usize / 4 + 1);
    let mut pending: u32 = 0;
    let mut pending_bits = 0;

    for digit in digits.bytes().rev() {
        pending |= u32::from(digit - b'0') << pending_bits;
        pending_bits += bits_per_digit;
        while pending_bits >= 4 {
            nibbles.push(pending & 0xf);
            pending >>= 4;
            pending_bits -= 4;
        }
    }
    if pending_bits > 0 {
        nibbles.push(pending);
    }

    nibbles
        .iter()
        .rev()
        .map(|&nibble| char::from_digit(nibble, 16).unwrap_or('0'))
        .collect()
}

/// Convert decimal digits to hex through 64-bit limbs: 19 decimal digits at a
/// time, the accumulator is multiplied by `10^19` and the chunk added.
fn decimal_to_hex(digits: &str) -> String {
    const CHUNK: usize = 19;

    let mut limbs: Vec<u64> = Vec::with_capacity(digits.len() / CHUNK + 1);
    let first = match digits.len() % CHUNK {
        0 => CHUNK,
        partial => partial,
    };
    let mut start = 0;
    let mut end = first.min(digits.len());

    while start < digits.len() {
        let chunk = &digits[start..end];
        let scale = 10u64.pow(u32::try_from(chunk.len()).unwrap_or(0));
        let mut carry = chunk.parse::<u64>().unwrap_or(0);

        for limb in &mut limbs {
            let product = u128::from(*limb) * u128::from(scale) + u128::from(carry);
            *limb = product as u64;
            carry = (product >> 64) as u64;
        }
        if carry > 0 {
            limbs.push(carry);
        }

        start = end;
        end += CHUNK;
    }

    let mut hex = String::with_capacity(limbs.len() * 16);
    let mut limbs = limbs.iter().rev();
    match limbs.next() {
        Some(top) => hex.push_str(&format!("{top:x}")),
        None => hex.push('0'),
    }
    for limb in limbs {
        hex.push_str(&format!("{limb:016x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::{
        float_identity, identity, is_decimal, literal, normalized, to_f64, to_hex_literal, to_i128,
        to_i64, Identity, DECIMAL_IDENTITY_MAX_DIGITS, HEX_IDENTITY_MAX_BITS,
    };

    fn big(hex: &str) -> Identity {
        Identity::Big(hex.to_owned())
    }

    #[test]
    fn normalized_keeps_a_literal_as_is() {
        // Already a literal: no copy is made.
        assert_eq!(normalized("99999999999999999999"), None);
        assert_eq!(normalized("-0xFFFFFFFFFFFFFFFFFF"), None);
        assert_eq!(normalized("0o7777777777777777777777"), None);
        assert_eq!(normalized("0b1"), None);
    }

    #[test]
    fn normalized_drops_plus_and_underscores() {
        assert_eq!(literal("+99999999999999999999"), "99999999999999999999");
        assert_eq!(
            literal("-1_000_000_000_000_000_000"),
            "-1000000000000000000"
        );
        assert_eq!(literal("0xff_ff"), "0xffff");
        assert_eq!(literal("+0b1_0"), "0b10");
    }

    #[test]
    fn normalized_reads_c_style_octal_as_base_8() {
        assert_eq!(literal("0777"), "0o777");
        assert_eq!(literal("-07_77"), "-0o777");
        assert_eq!(literal("0_777"), "0o777");
    }

    #[test]
    fn identity_is_shared_by_every_spelling() {
        let expected = big("ffffffffffffffffff");
        for spelling in [
            "0xffffffffffffffffff",
            "0xFFFFFFFFFFFFFFFFFF",
            "0x0000ffffffffffffffffff",
            "4722366482869645213695",
            "0o777777777777777777777777",
            "0b111111111111111111111111111111111111111111111111111111111111111111111111",
        ] {
            assert_eq!(identity(spelling), expected, "{spelling}");
        }
        assert_eq!(
            identity("-4722366482869645213695"),
            big("-ffffffffffffffffff")
        );
    }

    #[test]
    fn identity_of_a_value_that_fits_is_the_int() {
        assert_eq!(identity("-9223372036854775808"), Identity::Int(i64::MIN));
        assert_eq!(identity("-0x8000000000000000"), Identity::Int(i64::MIN));
        assert_eq!(identity("9223372036854775808"), big("8000000000000000"));
    }

    #[test]
    fn a_long_decimal_keeps_its_digits_as_identity() {
        let longest = "9".repeat(DECIMAL_IDENTITY_MAX_DIGITS);
        assert!(matches!(identity(&longest), Identity::Big(_)));

        let longer = format!("-{longest}9");
        assert_eq!(identity(&longer), Identity::Decimal(longer.clone()));
        assert_eq!(identity(&longer).to_string(), format!("d{longer}"));
    }

    #[test]
    fn hex_identity_bits_stay_within_the_decimal_digits() {
        // The largest value of that many bits writes in at most the digits
        // a decimal literal is still converted for.
        let bits = u32::try_from(HEX_IDENTITY_MAX_BITS).unwrap();
        let digits = f64::from(bits) * std::f64::consts::LOG10_2;
        assert!(digits.ceil() <= DECIMAL_IDENTITY_MAX_DIGITS as f64);
        assert_eq!(HEX_IDENTITY_MAX_BITS, 14280);
    }

    #[test]
    fn decimal_to_hex_crosses_limb_boundaries() {
        // 2^64 and 2^128 sit exactly on a limb boundary.
        assert_eq!(identity("18446744073709551616"), big("10000000000000000"));
        assert_eq!(
            identity("340282366920938463463374607431768211456"),
            big("100000000000000000000000000000000")
        );
        // 10^19 is exactly one chunk of decimal digits.
        assert_eq!(
            identity("100000000000000000000000000000000000000"),
            big("4b3b4ca85a86c47a098a224000000000")
        );
    }

    #[test]
    fn float_identity_matches_the_integer() {
        assert_eq!(float_identity(1e20), "56bc75e2d63100000");
        assert_eq!(float_identity(-(2f64.powi(64))), "-10000000000000000");
        assert_eq!(
            Identity::Big(float_identity(1e20)),
            identity("100000000000000000000")
        );
    }

    #[test]
    fn exact_and_lossy_conversions() {
        assert_eq!(to_i128("0x10000000000000000"), Some(1 << 64));
        assert_eq!(to_i128("-0o2000000000000000000000"), Some(-(1 << 64)));
        assert_eq!(to_i128(&format!("0x1{}", "0".repeat(40))), None);
        assert_eq!(to_i64("0x8000000000000000"), None);

        assert_eq!(to_f64("0x10000000000000000"), 2f64.powi(64));
        assert_eq!(to_f64("-18446744073709551616"), -(2f64.powi(64)));
        assert_eq!(to_f64(&format!("0x{}", "f".repeat(300))), f64::INFINITY);
        // 2^64 + 2^11 + 1 is just past halfway between two doubles, so it
        // rounds up; without the sticky bit it would round down to 2^64.
        assert_eq!(
            to_f64(&format!("0x{:x}", (1u128 << 64) + (1 << 11) + 1)),
            ((1u128 << 64) + (1 << 12)) as f64
        );
    }

    #[test]
    fn radix_helpers() {
        assert!(is_decimal("-12345678901234567890"));
        assert!(!is_decimal("0x10000000000000000"));
        assert_eq!(to_hex_literal("-0b10000"), "-0x10");
    }
}
