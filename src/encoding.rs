//! Byte encoding for decimal values.
//!
//! This module implements a lexicographically sortable encoding for decimal numbers.
//! The encoding ensures that byte-wise comparison yields the same result as numerical comparison.
//!
//! ## Encoding Format
//!
//! ```text
//! [sign byte] [exponent bytes] [mantissa bytes]
//! ```
//!
//! - **Sign byte**: 0x00 for negative, 0x80 for zero, 0xFF for positive
//! - **Exponent**: A 2-byte biased value for exponents through `49148`; larger
//!   exponents use `0xFFFD` followed by a 4-byte exponent. `0xFFFE` and
//!   `0xFFFF` remain reserved for `+Infinity` and `NaN`. Negative values use
//!   the complemented field: the escape marker is `0x0002` and `0x0000` is
//!   reserved for `-Infinity`.
//! - **Mantissa**: BCD-encoded digits, 2 per byte. Negative numbers store the
//!   nine's complement of each digit and end with a `0xFF` terminator byte.
//!
//! The mantissa carries no length, so a mantissa that is a prefix of a longer one
//! compares as smaller. That is right for positive numbers (`0.5 < 0.51`) and
//! wrong for negative ones (`-0.5 > -0.51`). The terminator sorts above every
//! complemented digit pair (at most `0x99`), so the shorter negative mantissa
//! compares as greater. A bitwise inversion would not do: an inverted `00` pair
//! is `0xFF` and would tie with the terminator.
//!
//! Negative mantissas written without the terminator (bitwise-inverted BCD) are
//! still decoded. They never end in `0xFF`, which is how the two layouts are told
//! apart. See `Decimal::to_legacy_bytes` for producing that layout.
//!
//! ## Special Values (PostgreSQL compatible)
//!
//! - **-Infinity**: Sorts less than all negative numbers
//! - **+Infinity**: Sorts greater than all positive numbers
//! - **NaN**: Sorts greater than +Infinity (per PostgreSQL semantics)
//!
//! ## Sort Order
//!
//! ```text
//! -Infinity < negatives < zero < positives < +Infinity < NaN
//! ```

use thiserror::Error;

/// Sign byte values for regular numbers
pub(crate) const SIGN_NEGATIVE: u8 = 0x00;
pub(crate) const SIGN_ZERO: u8 = 0x80;
pub(crate) const SIGN_POSITIVE: u8 = 0xFF;

/// Ends a negative mantissa. Must sort above every nine's-complemented digit pair
/// (at most `0x99`) so a shorter mantissa sorts after any longer one it prefixes.
pub(crate) const NEGATIVE_MANTISSA_TERMINATOR: u8 = 0xFF;

/// Special value encodings (designed for correct lexicographic ordering)
/// -Infinity: [0x00, 0x00, 0x00] - sorts before all negative numbers
pub const ENCODING_NEG_INFINITY: [u8; 3] = [0x00, 0x00, 0x00];
/// +Infinity: [0xFF, 0xFF, 0xFE] - sorts after all positive numbers
pub const ENCODING_POS_INFINITY: [u8; 3] = [0xFF, 0xFF, 0xFE];
/// NaN: [0xFF, 0xFF, 0xFF] - sorts after +Infinity (PostgreSQL semantics)
pub const ENCODING_NAN: [u8; 3] = [0xFF, 0xFF, 0xFF];

/// Reserved exponent values (to distinguish special values from regular numbers)
const RESERVED_NEG_INFINITY_EXP: u16 = 0x0000; // For negative sign byte
const RESERVED_POS_INFINITY_EXP: u16 = 0xFFFE; // For positive sign byte
const RESERVED_NAN_EXP: u16 = 0xFFFF; // For positive sign byte

/// Exponent bias to make all exponents positive for encoding
const EXPONENT_BIAS: i32 = 16384;

/// Written into the inline exponent field when the exponent is too large to fit
/// there. On the positive side it sits directly below +Infinity (0xFFFE), so an
/// escaped value sorts above every inline positive and below +Infinity; the
/// negative side inherits the mirrored position from the usual inversion.
const ESCAPED_EXPONENT_MARKER: u16 = 0xFFFD;

/// Largest exponent still representable inline. The top three biased values are
/// reserved for the escape marker, +Infinity and NaN.
const MAX_INLINE_EXPONENT: i32 = 0xFFFC - EXPONENT_BIAS;

/// Width of the extended exponent written after the escape marker.
const EXTENDED_EXPONENT_LEN: usize = 4;

/// Bound decoded exponents to keep `format_decimal` allocations reasonable.
/// This also covers the complete finite PostgreSQL NUMERIC exponent range.
const MAX_EXPONENT: i32 = 131_072;
/// The lower bound reserves `0x0000` for negative infinity and covers the
/// smallest exponent emitted by PostgreSQL NUMERIC.
const MIN_EXPONENT: i32 = -EXPONENT_BIAS + 1;

/// Errors that can occur during decimal encoding/decoding.
#[derive(Error, Debug, Clone, PartialEq)]
pub enum DecimalError {
    /// The input string format is invalid.
    #[error("Invalid format: {0}")]
    InvalidFormat(String),

    /// The number exceeds the supported precision range.
    #[error("Precision overflow: exponent out of range")]
    PrecisionOverflow,

    /// The encoded bytes are invalid.
    #[error("Invalid encoding")]
    InvalidEncoding,
}

/// Special decimal values (IEEE 754 / PostgreSQL compatible)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialValue {
    /// Positive infinity
    Infinity,
    /// Negative infinity
    NegInfinity,
    /// Not a Number
    NaN,
}

/// Encodes a decimal string to sortable bytes.
pub fn encode_decimal(value: &str) -> Result<Vec<u8>, DecimalError> {
    // Check for special values first
    if let Some(special) = parse_special_value(value) {
        return Ok(encode_special_value(special));
    }

    let (is_negative, digits, exponent) = parse_decimal(value)?;

    // Handle zero
    if digits.is_empty() {
        return Ok(vec![SIGN_ZERO]);
    }

    let mut result = Vec::with_capacity(1 + 2 + digits.len().div_ceil(2));

    // Sign byte
    result.push(if is_negative {
        SIGN_NEGATIVE
    } else {
        SIGN_POSITIVE
    });

    // Encode exponent
    encode_exponent(&mut result, exponent, is_negative);

    // Encode mantissa (BCD, 2 digits per byte)
    encode_mantissa(&mut result, &digits, is_negative);

    Ok(result)
}

/// Parses special value strings (case-insensitive).
fn parse_special_value(value: &str) -> Option<SpecialValue> {
    let trimmed = value.trim();
    let lower = trimmed.to_lowercase();

    match lower.as_str() {
        "infinity" | "inf" | "+infinity" | "+inf" => Some(SpecialValue::Infinity),
        "-infinity" | "-inf" => Some(SpecialValue::NegInfinity),
        "nan" | "-nan" | "+nan" => Some(SpecialValue::NaN), // PostgreSQL treats all NaN as equal
        _ => None,
    }
}

/// Encodes a special value to bytes.
pub fn encode_special_value(special: SpecialValue) -> Vec<u8> {
    match special {
        SpecialValue::NegInfinity => ENCODING_NEG_INFINITY.to_vec(),
        SpecialValue::Infinity => ENCODING_POS_INFINITY.to_vec(),
        SpecialValue::NaN => ENCODING_NAN.to_vec(),
    }
}

/// Checks if bytes represent a special value.
pub fn decode_special_value(bytes: &[u8]) -> Option<SpecialValue> {
    if bytes.len() == 3 {
        if bytes == ENCODING_NEG_INFINITY {
            return Some(SpecialValue::NegInfinity);
        }
        if bytes == ENCODING_POS_INFINITY {
            return Some(SpecialValue::Infinity);
        }
        if bytes == ENCODING_NAN {
            return Some(SpecialValue::NaN);
        }
    }
    None
}

/// Encodes a decimal string with precision and scale constraints.
///
/// # Arguments
/// * `value` - The decimal string to encode
/// * `precision` - Maximum total significant digits (None = unlimited)
/// * `scale` - Number of digits after decimal point; negative values round to left of decimal
///
/// # PostgreSQL Compatibility
/// Supports negative scale (rounds to powers of 10):
/// - scale = -3 rounds to nearest 1000
/// - NUMERIC(2, -3) allows values like -99000 to 99000
pub fn encode_decimal_with_constraints(
    value: &str,
    precision: Option<u32>,
    scale: Option<i32>,
) -> Result<Vec<u8>, DecimalError> {
    // Handle special values - they ignore precision/scale
    if parse_special_value(value).is_some() {
        return encode_decimal(value);
    }

    let truncated = truncate_decimal(value, precision, scale)?;
    encode_decimal(&truncated)
}

/// Decodes bytes back to a decimal string.
pub fn decode_to_string(bytes: &[u8]) -> Result<String, DecimalError> {
    if bytes.is_empty() {
        return Err(DecimalError::InvalidEncoding);
    }

    // Check for special values first
    if let Some(special) = decode_special_value(bytes) {
        return Ok(match special {
            SpecialValue::NegInfinity => "-Infinity".to_string(),
            SpecialValue::Infinity => "Infinity".to_string(),
            SpecialValue::NaN => "NaN".to_string(),
        });
    }

    let sign_byte = bytes[0];

    // Handle zero
    if sign_byte == SIGN_ZERO {
        return Ok("0".to_string());
    }

    let is_negative = sign_byte == SIGN_NEGATIVE;

    if sign_byte != SIGN_NEGATIVE && sign_byte != SIGN_POSITIVE {
        return Err(DecimalError::InvalidEncoding);
    }

    // Decode exponent (also validates it's not a reserved value)
    let (exponent, mantissa_start) = decode_exponent(&bytes[1..], is_negative)?;

    // Decode mantissa
    let mantissa_bytes = &bytes[1 + mantissa_start..];
    let digits = decode_mantissa(mantissa_bytes, is_negative)?;

    // Format as string
    format_decimal(is_negative, &digits, exponent)
}

/// Decodes bytes back to a decimal string with a specific scale.
///
/// This ensures the output has at least `scale` decimal places, adding trailing
/// zeros if needed. This is useful for PostgreSQL NUMERIC display formatting.
///
/// Existing fractional digits are never rounded or truncated. A nonpositive scale
/// returns the normalized string. NaN and infinities are returned without padding.
///
/// Both current and legacy negative encodings are accepted. Invalid bytes return
/// [`DecimalError`].
///
/// # Arguments
/// * `bytes` - The encoded decimal bytes
/// * `scale` - Number of decimal places to ensure in the output
///
/// # Examples
/// ```
/// // If bytes represent "1", with scale 18, returns "1.000000000000000000"
/// // If bytes represent "1.5", with scale 18, returns "1.500000000000000000"
/// use decimal_bytes::{Decimal, decode_to_string_with_scale};
///
/// let decimal: Decimal = "1.5".parse().unwrap();
/// assert_eq!(decode_to_string_with_scale(decimal.as_bytes(), 3).unwrap(), "1.500");
/// assert_eq!(decode_to_string_with_scale(decimal.as_bytes(), 0).unwrap(), "1.5");
/// assert!(decode_to_string_with_scale(&[], 2).is_err());
/// ```
pub fn decode_to_string_with_scale(bytes: &[u8], scale: i32) -> Result<String, DecimalError> {
    // First decode to normalized string
    let normalized = decode_to_string(bytes)?;

    // Handle special values - they don't get scale formatting
    if normalized == "NaN" || normalized == "Infinity" || normalized == "-Infinity" {
        return Ok(normalized);
    }

    // If scale <= 0, no decimal places needed
    if scale <= 0 {
        return Ok(normalized);
    }

    let scale = scale as usize;

    // Find the decimal point position
    if let Some(dot_pos) = normalized.find('.') {
        let current_decimals = normalized.len() - dot_pos - 1;
        if current_decimals >= scale {
            // Already has enough decimal places
            Ok(normalized)
        } else {
            // Need to add trailing zeros
            let zeros_needed = scale - current_decimals;
            Ok(format!("{}{}", normalized, "0".repeat(zeros_needed)))
        }
    } else {
        // No decimal point - add one with the required zeros
        Ok(format!("{}.{}", normalized, "0".repeat(scale)))
    }
}

/// Parses a decimal string into sign, digits, and exponent.
fn parse_decimal(value: &str) -> Result<(bool, Vec<u8>, i32), DecimalError> {
    let value = value.trim();
    let mut chars = value.chars().peekable();

    // Handle sign
    let is_negative = if chars.peek() == Some(&'-') {
        chars.next();
        true
    } else if chars.peek() == Some(&'+') {
        chars.next();
        false
    } else {
        false
    };

    // Collect the numeric part (before 'e' or 'E')
    let mut integer_part = String::new();
    let mut fractional_part = String::new();
    let mut seen_decimal = false;
    let mut seen_exponent_marker = false;

    while let Some(&c) = chars.peek() {
        if c == '.' {
            if seen_decimal {
                return Err(DecimalError::InvalidFormat(
                    "Multiple decimal points".to_string(),
                ));
            }
            seen_decimal = true;
            chars.next();
        } else if c.is_ascii_digit() {
            if seen_decimal {
                fractional_part.push(c);
            } else {
                integer_part.push(c);
            }
            chars.next();
        } else if c == 'e' || c == 'E' {
            seen_exponent_marker = true;
            chars.next();
            break;
        } else {
            return Err(DecimalError::InvalidFormat(format!(
                "Invalid character: {}",
                c
            )));
        }
    }

    // Parse exponent (required if 'e' or 'E' was seen)
    let mut exp_offset: i64 = 0;
    if seen_exponent_marker {
        if chars.peek().is_none() {
            return Err(DecimalError::InvalidFormat(
                "Missing exponent after 'e'".to_string(),
            ));
        }
        let exp_str: String = chars.collect();
        exp_offset = exp_str
            .parse()
            .map_err(|_| DecimalError::InvalidFormat(format!("Invalid exponent: {}", exp_str)))?;
    }

    // Handle empty input
    if integer_part.is_empty() && fractional_part.is_empty() {
        return Ok((false, vec![], 0));
    }

    // If only fractional part, integer part is "0"
    if integer_part.is_empty() {
        integer_part.push('0');
    }

    // Remember where the decimal point was before combining
    let decimal_position = integer_part.len();

    // Combine all digits by appending fractional part (avoids extra allocation)
    integer_part.push_str(&fractional_part);
    let all_digits = integer_part;

    // Find the first and last non-zero digit positions
    let first_nonzero = all_digits.chars().position(|c| c != '0');
    let last_nonzero = all_digits.chars().rev().position(|c| c != '0');

    // If all zeros, return zero
    if first_nonzero.is_none() {
        return Ok((false, vec![], 0));
    }

    let first_nonzero = first_nonzero.unwrap();
    let last_nonzero = all_digits.len() - 1 - last_nonzero.unwrap();

    // Extract the significant digits
    let significant = &all_digits[first_nonzero..=last_nonzero];

    // Calculate the exponent without allowing malformed input to overflow.
    let decimal_position =
        i64::try_from(decimal_position).map_err(|_| DecimalError::PrecisionOverflow)?;
    let first_nonzero =
        i64::try_from(first_nonzero).map_err(|_| DecimalError::PrecisionOverflow)?;
    let exponent = decimal_position
        .checked_sub(first_nonzero)
        .and_then(|exponent| exponent.checked_add(exp_offset))
        .ok_or(DecimalError::PrecisionOverflow)?;

    // Convert significant digits to bytes
    let digits: Vec<u8> = significant
        .chars()
        .map(|c| c.to_digit(10).unwrap() as u8)
        .collect();

    // Validate exponent range
    if !(i64::from(MIN_EXPONENT)..=i64::from(MAX_EXPONENT)).contains(&exponent) {
        return Err(DecimalError::PrecisionOverflow);
    }

    Ok((is_negative, digits, exponent as i32))
}

/// Encodes the exponent as variable-length bytes.
fn encode_exponent(result: &mut Vec<u8>, exponent: i32, is_negative: bool) {
    let escaped = exponent > MAX_INLINE_EXPONENT;
    let biased = if escaped {
        ESCAPED_EXPONENT_MARKER
    } else {
        (exponent + EXPONENT_BIAS) as u16
    };
    let encoded = if is_negative { !biased } else { biased };
    result.extend_from_slice(&encoded.to_be_bytes());

    if escaped {
        let extended = exponent as u32;
        let encoded = if is_negative { !extended } else { extended };
        result.extend_from_slice(&encoded.to_be_bytes());
    }
}

/// Decodes the exponent from bytes.
fn decode_exponent(bytes: &[u8], is_negative: bool) -> Result<(i32, usize), DecimalError> {
    if bytes.len() < 2 {
        return Err(DecimalError::InvalidEncoding);
    }

    let encoded = ((bytes[0] as u16) << 8) | (bytes[1] as u16);

    // Check for reserved values (should have been caught by decode_special_value)
    if is_negative && encoded == RESERVED_NEG_INFINITY_EXP {
        return Err(DecimalError::InvalidEncoding);
    }
    if !is_negative && (encoded == RESERVED_POS_INFINITY_EXP || encoded == RESERVED_NAN_EXP) {
        return Err(DecimalError::InvalidEncoding);
    }

    let biased = if is_negative { !encoded } else { encoded };

    if biased == ESCAPED_EXPONENT_MARKER {
        let extended = bytes
            .get(2..2 + EXTENDED_EXPONENT_LEN)
            .ok_or(DecimalError::InvalidEncoding)?;
        let raw = u32::from_be_bytes([extended[0], extended[1], extended[2], extended[3]]);
        let raw = if is_negative { !raw } else { raw };

        // Only exponents that genuinely need the escape belong in this form;
        // anything else would give a value two distinct encodings.
        let exponent = i32::try_from(raw).map_err(|_| DecimalError::InvalidEncoding)?;
        if !(MAX_INLINE_EXPONENT < exponent && exponent <= MAX_EXPONENT) {
            return Err(DecimalError::InvalidEncoding);
        }

        return Ok((exponent, 2 + EXTENDED_EXPONENT_LEN));
    }

    let exponent = (biased as i32) - EXPONENT_BIAS;
    if !(MIN_EXPONENT..=MAX_INLINE_EXPONENT).contains(&exponent) {
        return Err(DecimalError::InvalidEncoding);
    }

    Ok((exponent, 2))
}

/// Encodes the mantissa as BCD (2 digits per byte).
fn encode_mantissa(result: &mut Vec<u8>, digits: &[u8], is_negative: bool) {
    for pair in digits.chunks(2) {
        // An odd digit count is padded with a zero. For negatives the complement
        // turns the pad into a 9, which keeps `-0.5` above `-0.50001`.
        let byte = pack_bcd(pair);
        result.push(if is_negative {
            nines_complement(byte)
        } else {
            byte
        });
    }
    if is_negative {
        result.push(NEGATIVE_MANTISSA_TERMINATOR);
    }
}

/// Packs one or two digits into a BCD byte, zero-padding the low nibble.
#[inline]
fn pack_bcd(pair: &[u8]) -> u8 {
    (pair[0] << 4) | pair.get(1).copied().unwrap_or(0)
}

#[inline]
fn is_bcd(byte: u8) -> bool {
    (byte >> 4) <= 9 && (byte & 0x0F) <= 9
}

/// Nine's complement of both BCD nibbles at once. No borrow crosses between the
/// nibbles because neither exceeds 9.
#[inline]
fn nines_complement(bcd: u8) -> u8 {
    0x99 - bcd
}

/// How the digit pairs of a mantissa were transformed on the way in.
#[derive(Clone, Copy)]
enum MantissaLayout {
    Plain,
    /// Negative: nine's complement, followed by the terminator.
    Complemented,
    /// Negative, written before the terminator existed: bitwise inversion.
    Inverted,
}

/// Strips the terminator (when present) and reports which layout the bytes use.
fn split_mantissa(bytes: &[u8], is_negative: bool) -> (&[u8], MantissaLayout) {
    if !is_negative {
        return (bytes, MantissaLayout::Plain);
    }
    match bytes.split_last() {
        Some((&NEGATIVE_MANTISSA_TERMINATOR, body)) => (body, MantissaLayout::Complemented),
        _ => (bytes, MantissaLayout::Inverted),
    }
}

/// Decodes the mantissa from BCD bytes.
fn decode_mantissa(bytes: &[u8], is_negative: bool) -> Result<Vec<u8>, DecimalError> {
    let mut digits = Vec::with_capacity(bytes.len() * 2);
    decode_mantissa_into(bytes, is_negative, &mut digits)?;
    Ok(digits)
}

/// Decodes the mantissa from BCD bytes into a caller-provided buffer, so hot
/// loops can reuse one allocation across many decodes.
fn decode_mantissa_into(
    bytes: &[u8],
    is_negative: bool,
    digits: &mut Vec<u8>,
) -> Result<(), DecimalError> {
    digits.clear();
    digits.reserve(bytes.len() * 2);

    let (bytes, layout) = split_mantissa(bytes, is_negative);

    for &byte in bytes {
        let byte = match layout {
            MantissaLayout::Plain => byte,
            MantissaLayout::Complemented => {
                if !is_bcd(byte) {
                    return Err(DecimalError::InvalidEncoding);
                }
                nines_complement(byte)
            }
            MantissaLayout::Inverted => !byte,
        };
        if !is_bcd(byte) {
            return Err(DecimalError::InvalidEncoding);
        }

        digits.push(byte >> 4);
        digits.push(byte & 0x0F);
    }

    // Remove trailing zeros (padding)
    while digits.last() == Some(&0) && digits.len() > 1 {
        digits.pop();
    }

    Ok(())
}

/// Splits a finite negative encoding into its sign-plus-exponent head (returned)
/// and its decoded digits (written to `digits`). Returns `None` for anything that
/// is not a finite negative number.
fn split_negative<'a>(
    bytes: &'a [u8],
    digits: &mut Vec<u8>,
) -> Result<Option<&'a [u8]>, DecimalError> {
    if bytes.first() != Some(&SIGN_NEGATIVE) || decode_special_value(bytes).is_some() {
        return Ok(None);
    }
    let (_, mantissa_start) = decode_exponent(&bytes[1..], true)?;
    let head_len = 1 + mantissa_start;
    decode_mantissa_into(&bytes[head_len..], true, digits)?;
    Ok(Some(&bytes[..head_len]))
}

/// Re-encodes `bytes` in the layout that stored negative mantissas as
/// bitwise-inverted BCD with no terminator. Non-negative and special values are
/// identical in both layouts and are returned unchanged.
///
/// The two layouts do not sort together, so a store that already holds values in
/// the older layout has to keep receiving it until it is rebuilt.
pub(crate) fn to_legacy_encoding(bytes: &[u8]) -> Result<Vec<u8>, DecimalError> {
    let mut digits = Vec::new();
    let Some(head) = split_negative(bytes, &mut digits)? else {
        return Ok(bytes.to_vec());
    };
    let mut out = head.to_vec();
    out.extend(digits.chunks(2).map(|pair| !pack_bcd(pair)));
    Ok(out)
}

/// Returns `bytes` in the current layout, re-encoding a negative mantissa that
/// was written without the terminator. Everything else is copied as is.
pub(crate) fn canonicalize(bytes: &[u8]) -> Result<Vec<u8>, DecimalError> {
    if bytes.last() == Some(&NEGATIVE_MANTISSA_TERMINATOR) {
        return Ok(bytes.to_vec());
    }
    let mut digits = Vec::new();
    let Some(head) = split_negative(bytes, &mut digits)? else {
        return Ok(bytes.to_vec());
    };
    let mut out = head.to_vec();
    encode_mantissa(&mut out, &digits, true);
    Ok(out)
}

/// Decodes a finite value's parts without formatting a string:
/// `value = sign * 0.digits * 10^exponent`, digit values 0-9, most
/// significant first, trailing zeros stripped. Clears and refills `digits`
/// so a caller can reuse one buffer across many decodes.
///
/// Returns `Ok(None)` for NaN and +/-Infinity. Zero decodes to an empty
/// digit buffer with exponent 0.
pub fn decode_parts_into(
    bytes: &[u8],
    digits: &mut Vec<u8>,
) -> Result<Option<(bool, i32)>, DecimalError> {
    if bytes.is_empty() {
        return Err(DecimalError::InvalidEncoding);
    }

    if decode_special_value(bytes).is_some() {
        return Ok(None);
    }

    let sign_byte = bytes[0];

    if sign_byte == SIGN_ZERO {
        digits.clear();
        return Ok(Some((false, 0)));
    }

    let is_negative = sign_byte == SIGN_NEGATIVE;

    if sign_byte != SIGN_NEGATIVE && sign_byte != SIGN_POSITIVE {
        return Err(DecimalError::InvalidEncoding);
    }

    let (exponent, mantissa_start) = decode_exponent(&bytes[1..], is_negative)?;
    decode_mantissa_into(&bytes[1 + mantissa_start..], is_negative, digits)?;

    Ok(Some((is_negative, exponent)))
}

/// Formats digits and exponent back to a decimal string.
fn format_decimal(is_negative: bool, digits: &[u8], exponent: i32) -> Result<String, DecimalError> {
    if digits.is_empty() {
        return Ok("0".to_string());
    }

    let mut result = String::new();

    if is_negative {
        result.push('-');
    }

    let num_digits = digits.len() as i32;

    if exponent >= num_digits {
        // All digits are before the decimal point (integer part)
        for d in digits {
            result.push(char::from_digit(*d as u32, 10).unwrap());
        }
        // Add trailing zeros if needed
        for _ in 0..(exponent - num_digits) {
            result.push('0');
        }
    } else if exponent <= 0 {
        // All digits are after the decimal point
        result.push('0');
        result.push('.');
        for _ in 0..(-exponent) {
            result.push('0');
        }
        for d in digits {
            result.push(char::from_digit(*d as u32, 10).unwrap());
        }
    } else {
        // Some digits before decimal, some after
        let decimal_pos = exponent as usize;
        for (i, d) in digits.iter().enumerate() {
            if i == decimal_pos {
                result.push('.');
            }
            result.push(char::from_digit(*d as u32, 10).unwrap());
        }
    }

    Ok(result)
}

/// Truncates a decimal string to fit precision and scale constraints.
///
/// # PostgreSQL Compatibility
/// - Positive scale: digits after decimal point
/// - Negative scale: rounds to left of decimal (e.g., -3 rounds to nearest 1000)
/// - Precision: total significant (non-rounded) digits
fn truncate_decimal(
    value: &str,
    precision: Option<u32>,
    scale: Option<i32>,
) -> Result<String, DecimalError> {
    // Parse to get sign and parts
    let value = value.trim();
    let is_negative = value.starts_with('-');
    let value = value.trim_start_matches(['-', '+']);

    // Split into integer and fractional parts
    let (integer_part, fractional_part) = if let Some(dot_pos) = value.find('.') {
        (&value[..dot_pos], &value[dot_pos + 1..])
    } else {
        (value, "")
    };

    // Trim leading zeros from integer part (but keep at least one digit)
    let integer_part = integer_part.trim_start_matches('0');
    let integer_part = if integer_part.is_empty() {
        "0"
    } else {
        integer_part
    };

    let scale_val = scale.unwrap_or(0);

    // Handle negative scale (round to left of decimal point)
    if scale_val < 0 {
        let round_digits = (-scale_val) as usize;

        // Remove all fractional digits when scale is negative
        let mut int_str = integer_part.to_string();

        if int_str.len() <= round_digits {
            // Number is smaller than the rounding unit
            // Round: if the number >= half the rounding unit, round up to the unit
            let num_val: u64 = int_str.parse().unwrap_or(0);
            let rounding_unit = 10u64.pow(round_digits as u32);
            let half_unit = rounding_unit / 2;

            let result = if num_val >= half_unit {
                rounding_unit.to_string()
            } else {
                "0".to_string()
            };

            return if is_negative && result != "0" {
                Ok(format!("-{}", result))
            } else {
                Ok(result)
            };
        }

        // Round the integer part
        let keep_len = int_str.len() - round_digits;
        let keep_part = &int_str[..keep_len];
        let round_part = &int_str[keep_len..];

        // Check if we need to round up
        let first_rounded_digit = round_part.chars().next().unwrap_or('0');
        let mut result_int = keep_part.to_string();

        if first_rounded_digit >= '5' {
            result_int = add_one_to_integer(&result_int);
        }

        // Add trailing zeros
        int_str = format!("{}{}", result_int, "0".repeat(round_digits));

        // Apply precision constraint for negative scale
        if let Some(p) = precision {
            let max_significant = p as usize;
            let significant_len = result_int.trim_start_matches('0').len();
            if significant_len > max_significant && max_significant > 0 {
                // Truncate from left (keep least significant digits)
                let trimmed = &result_int[result_int.len().saturating_sub(max_significant)..];
                int_str = format!("{}{}", trimmed, "0".repeat(round_digits));
            }
        }

        return if is_negative && int_str != "0" {
            Ok(format!("-{}", int_str))
        } else {
            Ok(int_str)
        };
    }

    // Handle positive scale (normal case - digits after decimal)
    let scale_usize = scale_val as usize;

    // Apply scale constraint (truncate/round fractional part)
    let (mut integer_part, fractional_part) = if fractional_part.len() > scale_usize {
        // Round the last digit
        let truncated = &fractional_part[..scale_usize];
        let next_digit = fractional_part.chars().nth(scale_usize).unwrap_or('0');

        if next_digit >= '5' {
            // Round up - this may carry into integer part
            if scale_usize == 0 {
                // Rounding to integer
                (add_one_to_integer(integer_part), String::new())
            } else {
                let rounded = round_up(truncated);
                if rounded.len() > scale_usize {
                    // Carry into integer part
                    let new_int = add_one_to_integer(integer_part);
                    (new_int, "0".repeat(scale_usize))
                } else {
                    (integer_part.to_string(), rounded)
                }
            }
        } else {
            (integer_part.to_string(), truncated.to_string())
        }
    } else {
        (integer_part.to_string(), fractional_part.to_string())
    };

    // Apply precision constraint
    if let Some(p) = precision {
        let max_integer_digits = if (p as i32) > scale_val {
            (p as i32 - scale_val) as usize
        } else {
            0
        };

        if integer_part.len() > max_integer_digits && max_integer_digits > 0 {
            // Truncate from the left (keep least significant digits)
            integer_part = integer_part[integer_part.len() - max_integer_digits..].to_string();
        } else if max_integer_digits == 0 {
            integer_part = "0".to_string();
        }
    }

    // Reconstruct
    let result = if fractional_part.is_empty() || fractional_part.chars().all(|c| c == '0') {
        integer_part
    } else {
        format!("{}.{}", integer_part, fractional_part.trim_end_matches('0'))
    };

    if is_negative && result != "0" {
        Ok(format!("-{}", result))
    } else {
        Ok(result)
    }
}

/// Adds 1 to an integer string.
fn add_one_to_integer(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    let mut carry = true;

    for c in chars.iter_mut().rev() {
        if carry {
            if *c == '9' {
                *c = '0';
            } else {
                *c = char::from_digit(c.to_digit(10).unwrap() + 1, 10).unwrap();
                carry = false;
            }
        }
    }

    if carry {
        format!("1{}", chars.iter().collect::<String>())
    } else {
        chars.iter().collect()
    }
}

/// Rounds up a digit string by adding 1 to the last digit.
fn round_up(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    let mut carry = true;

    for c in chars.iter_mut().rev() {
        if carry {
            if *c == '9' {
                *c = '0';
            } else {
                *c = char::from_digit(c.to_digit(10).unwrap() + 1, 10).unwrap();
                carry = false;
            }
        }
    }

    if carry {
        // All 9s became 0s, prepend 1
        format!("1{}", chars.iter().collect::<String>())
    } else {
        chars.iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_roundtrip() {
        let values = vec![
            "0",
            "1",
            "-1",
            "123.456",
            "-123.456",
            "0.001",
            "0.1",
            "10",
            "100",
            "1000",
            "-0.001",
            "999999999999999999",
        ];

        for s in values {
            let encoded = encode_decimal(s).unwrap();
            let decoded = decode_to_string(&encoded).unwrap();
            // Re-encode to normalize
            let re_encoded = encode_decimal(&decoded).unwrap();
            assert_eq!(encoded, re_encoded, "Roundtrip failed for {}", s);
        }
    }

    #[test]
    fn test_lexicographic_ordering() {
        let values = vec![
            "-1000", "-100", "-10", "-1", "-0.1", "-0.01", "0", "0.01", "0.1", "1", "10", "100",
            "1000",
        ];

        let encoded: Vec<Vec<u8>> = values.iter().map(|s| encode_decimal(s).unwrap()).collect();

        // Verify encoding preserves order
        for i in 0..encoded.len() - 1 {
            assert!(
                encoded[i] < encoded[i + 1],
                "Ordering failed: {} should be < {}",
                values[i],
                values[i + 1]
            );
        }
    }

    #[test]
    fn test_negative_prefix_ordering() {
        // Each negative mantissa here is a prefix of the next one's digits, or
        // shares its leading digits with it, which is where the terminator and
        // the nine's complement matter.
        let values = vec![
            "-50000",
            "-49999",
            "-49998",
            "-49990",
            "-49000",
            "-5.1",
            "-5.0001",
            "-5",
            "-1.500001",
            "-1.5",
            "-0.51",
            "-0.50001",
            "-0.5",
            "-0.4999",
            "-0.49",
        ];

        let encoded: Vec<Vec<u8>> = values.iter().map(|s| encode_decimal(s).unwrap()).collect();

        for i in 0..encoded.len() - 1 {
            assert!(
                encoded[i] < encoded[i + 1],
                "Ordering failed: {} should be < {}",
                values[i],
                values[i + 1]
            );
        }
    }

    #[test]
    fn test_negative_mantissa_layout() {
        // -1: sign, inverted biased exponent 0x4001, nine's complement of 0x10, terminator
        assert_eq!(
            encode_decimal("-1").unwrap(),
            vec![0x00, 0xBF, 0xFE, 0x89, 0xFF]
        );
        // -100001: digits 1,0,0,0,0,1 -> pairs 0x10 0x00 0x01
        assert_eq!(
            encode_decimal("-100001").unwrap(),
            vec![0x00, 0xBF, 0xF9, 0x89, 0x99, 0x98, 0xFF]
        );
    }

    #[test]
    fn test_legacy_negative_encoding() {
        // Bitwise-inverted BCD, no terminator.
        assert_eq!(
            to_legacy_encoding(&encode_decimal("-1").unwrap()).unwrap(),
            vec![0x00, 0xBF, 0xFE, 0xEF]
        );
        assert_eq!(
            to_legacy_encoding(&encode_decimal("-100001").unwrap()).unwrap(),
            vec![0x00, 0xBF, 0xF9, 0xEF, 0xFF, 0xFE]
        );

        for s in [
            "-1",
            "-100001",
            "-0.5",
            "-123.456",
            "-99999999999999999999.9999999999",
            "-0.000000000000000001",
            "0",
            "1",
            "123.456",
            "Infinity",
            "-Infinity",
            "NaN",
        ] {
            let current = encode_decimal(s).unwrap();
            let legacy = to_legacy_encoding(&current).unwrap();
            assert_eq!(
                decode_to_string(&legacy).unwrap(),
                decode_to_string(&current).unwrap(),
                "legacy decode differs for {s}"
            );
            let mut digits = Vec::new();
            let mut legacy_digits = Vec::new();
            assert_eq!(
                decode_parts_into(&current, &mut digits).unwrap(),
                decode_parts_into(&legacy, &mut legacy_digits).unwrap(),
                "legacy parts differ for {s}"
            );
            assert_eq!(digits, legacy_digits, "legacy digits differ for {s}");
            assert_eq!(
                canonicalize(&legacy).unwrap(),
                current,
                "canonicalize failed for {s}"
            );
            assert_eq!(
                canonicalize(&current).unwrap(),
                current,
                "canonicalize changed {s}"
            );
            if !s.starts_with('-') || s == "-Infinity" {
                assert_eq!(legacy, current, "non-negative layout changed for {s}");
            }
        }
    }

    #[test]
    fn test_invalid_negative_mantissa_bytes() {
        // A nine's-complemented pair can't have a nibble above 9.
        assert_eq!(
            decode_to_string(&[0x00, 0xBF, 0xFE, 0xAF, 0xFF]),
            Err(DecimalError::InvalidEncoding)
        );
        // Neither can an inverted one, once inverted back.
        assert_eq!(
            decode_to_string(&[0x00, 0xBF, 0xFE, 0x0F]),
            Err(DecimalError::InvalidEncoding)
        );
    }

    #[test]
    fn test_zero_encoding() {
        let encoded = encode_decimal("0").unwrap();
        assert_eq!(encoded, vec![SIGN_ZERO]);

        let encoded = encode_decimal("0.0").unwrap();
        assert_eq!(encoded, vec![SIGN_ZERO]);

        let encoded = encode_decimal("-0").unwrap();
        assert_eq!(encoded, vec![SIGN_ZERO]);
    }

    #[test]
    fn test_truncate_scale() {
        assert_eq!(
            truncate_decimal("123.456", None, Some(2)).unwrap(),
            "123.46"
        );
        assert_eq!(
            truncate_decimal("123.454", None, Some(2)).unwrap(),
            "123.45"
        );
        assert_eq!(truncate_decimal("123.995", None, Some(2)).unwrap(), "124");
        assert_eq!(truncate_decimal("9.999", None, Some(2)).unwrap(), "10");
    }

    #[test]
    fn test_storage_efficiency() {
        // 9 digit number: should be ~1 sign + 2 exp + 5 mantissa = 8 bytes
        let encoded = encode_decimal("123456789").unwrap();
        assert!(
            encoded.len() <= 8,
            "Expected <= 8 bytes, got {}",
            encoded.len()
        );

        // Small decimal
        let encoded = encode_decimal("0.1").unwrap();
        assert!(
            encoded.len() <= 4,
            "Expected <= 4 bytes, got {}",
            encoded.len()
        );
    }

    // ==================== Special Values Tests ====================

    #[test]
    fn test_special_value_encoding() {
        // Test encoding special values
        let pos_inf = encode_decimal("Infinity").unwrap();
        assert_eq!(pos_inf, ENCODING_POS_INFINITY.to_vec());

        let neg_inf = encode_decimal("-Infinity").unwrap();
        assert_eq!(neg_inf, ENCODING_NEG_INFINITY.to_vec());

        let nan = encode_decimal("NaN").unwrap();
        assert_eq!(nan, ENCODING_NAN.to_vec());
    }

    #[test]
    fn test_special_value_decoding() {
        // Test decoding special values
        assert_eq!(
            decode_to_string(&ENCODING_POS_INFINITY).unwrap(),
            "Infinity"
        );
        assert_eq!(
            decode_to_string(&ENCODING_NEG_INFINITY).unwrap(),
            "-Infinity"
        );
        assert_eq!(decode_to_string(&ENCODING_NAN).unwrap(), "NaN");
    }

    #[test]
    fn test_special_value_parsing_variants() {
        // Test various ways to write special values (case-insensitive)
        let variants = vec![
            ("infinity", "Infinity"),
            ("Infinity", "Infinity"),
            ("INFINITY", "Infinity"),
            ("inf", "Infinity"),
            ("Inf", "Infinity"),
            ("+infinity", "Infinity"),
            ("+inf", "Infinity"),
            ("-infinity", "-Infinity"),
            ("-inf", "-Infinity"),
            ("-Infinity", "-Infinity"),
            ("nan", "NaN"),
            ("NaN", "NaN"),
            ("NAN", "NaN"),
            ("-nan", "NaN"), // PostgreSQL treats -NaN as NaN
            ("+nan", "NaN"),
        ];

        for (input, expected) in variants {
            let encoded = encode_decimal(input).unwrap();
            let decoded = decode_to_string(&encoded).unwrap();
            assert_eq!(decoded, expected, "Failed for input: {}", input);
        }
    }

    #[test]
    fn test_special_value_ordering() {
        // PostgreSQL order: -Infinity < negatives < zero < positives < Infinity < NaN
        let values = vec![
            "-Infinity",
            "-1000000",
            "-1",
            "-0.001",
            "0",
            "0.001",
            "1",
            "1000000",
            "Infinity",
            "NaN",
        ];

        let encoded: Vec<Vec<u8>> = values.iter().map(|s| encode_decimal(s).unwrap()).collect();

        // Verify ordering
        for i in 0..encoded.len() - 1 {
            assert!(
                encoded[i] < encoded[i + 1],
                "Special value ordering failed: {} should be < {} (bytes: {:?} < {:?})",
                values[i],
                values[i + 1],
                encoded[i],
                encoded[i + 1]
            );
        }
    }

    #[test]
    fn test_special_value_roundtrip() {
        let values = vec!["Infinity", "-Infinity", "NaN"];

        for s in values {
            let encoded = encode_decimal(s).unwrap();
            let decoded = decode_to_string(&encoded).unwrap();
            let re_encoded = encode_decimal(&decoded).unwrap();
            assert_eq!(
                encoded, re_encoded,
                "Special value roundtrip failed for {}",
                s
            );
        }
    }

    #[test]
    fn test_decode_special_value_helper() {
        assert_eq!(
            decode_special_value(&ENCODING_POS_INFINITY),
            Some(SpecialValue::Infinity)
        );
        assert_eq!(
            decode_special_value(&ENCODING_NEG_INFINITY),
            Some(SpecialValue::NegInfinity)
        );
        assert_eq!(decode_special_value(&ENCODING_NAN), Some(SpecialValue::NaN));

        // Regular values should return None
        let regular = encode_decimal("123.456").unwrap();
        assert_eq!(decode_special_value(&regular), None);

        let zero = encode_decimal("0").unwrap();
        assert_eq!(decode_special_value(&zero), None);
    }

    // ==================== Negative Scale Tests ====================

    #[test]
    fn test_negative_scale_basic() {
        // Round to nearest 10
        assert_eq!(truncate_decimal("123", None, Some(-1)).unwrap(), "120");
        assert_eq!(truncate_decimal("125", None, Some(-1)).unwrap(), "130");
        assert_eq!(truncate_decimal("124", None, Some(-1)).unwrap(), "120");

        // Round to nearest 100
        assert_eq!(truncate_decimal("1234", None, Some(-2)).unwrap(), "1200");
        assert_eq!(truncate_decimal("1250", None, Some(-2)).unwrap(), "1300");
        assert_eq!(truncate_decimal("1249", None, Some(-2)).unwrap(), "1200");

        // Round to nearest 1000
        assert_eq!(truncate_decimal("12345", None, Some(-3)).unwrap(), "12000");
        assert_eq!(truncate_decimal("12500", None, Some(-3)).unwrap(), "13000");
    }

    #[test]
    fn test_negative_scale_small_numbers() {
        // When number is smaller than rounding unit
        assert_eq!(truncate_decimal("499", None, Some(-3)).unwrap(), "0");
        assert_eq!(truncate_decimal("500", None, Some(-3)).unwrap(), "1000");
        assert_eq!(truncate_decimal("999", None, Some(-3)).unwrap(), "1000");

        assert_eq!(truncate_decimal("49", None, Some(-2)).unwrap(), "0");
        assert_eq!(truncate_decimal("50", None, Some(-2)).unwrap(), "100");
    }

    #[test]
    fn test_negative_scale_with_precision() {
        // NUMERIC(2, -3): max 2 significant digits, round to nearest 1000
        assert_eq!(
            truncate_decimal("12345", Some(2), Some(-3)).unwrap(),
            "12000"
        );
        // 99999 rounded to nearest 1000 = 100000
        // "100" significant part exceeds precision 2, truncated from left to "00"
        // Final: "00" + "000" trailing zeros = "00000"
        // Note: PostgreSQL would error here; we truncate instead
        assert_eq!(
            truncate_decimal("99999", Some(2), Some(-3)).unwrap(),
            "00000"
        );
    }

    #[test]
    fn test_negative_scale_negative_numbers() {
        assert_eq!(truncate_decimal("-123", None, Some(-1)).unwrap(), "-120");
        assert_eq!(truncate_decimal("-125", None, Some(-1)).unwrap(), "-130");
        assert_eq!(truncate_decimal("-1234", None, Some(-2)).unwrap(), "-1200");
    }

    #[test]
    fn test_negative_scale_with_decimal_input() {
        // Fractional part is ignored with negative scale
        assert_eq!(truncate_decimal("123.456", None, Some(-1)).unwrap(), "120");
        assert_eq!(
            truncate_decimal("1234.999", None, Some(-2)).unwrap(),
            "1200"
        );
    }

    #[test]
    fn test_negative_scale_encoding_ordering() {
        // Verify ordering is preserved with negative scale rounding
        let values = vec!["-1000", "-100", "0", "100", "1000"];

        let encoded: Vec<Vec<u8>> = values
            .iter()
            .map(|s| encode_decimal_with_constraints(s, None, Some(-2)).unwrap())
            .collect();

        for i in 0..encoded.len() - 1 {
            assert!(
                encoded[i] < encoded[i + 1],
                "Negative scale ordering failed: {} should be < {}",
                values[i],
                values[i + 1]
            );
        }
    }

    #[test]
    fn test_special_values_ignore_precision_scale() {
        // Special values should pass through unchanged regardless of precision/scale
        let inf = encode_decimal_with_constraints("Infinity", Some(5), Some(2)).unwrap();
        assert_eq!(inf, ENCODING_POS_INFINITY.to_vec());

        let neg_inf = encode_decimal_with_constraints("-Infinity", Some(5), Some(2)).unwrap();
        assert_eq!(neg_inf, ENCODING_NEG_INFINITY.to_vec());

        let nan = encode_decimal_with_constraints("NaN", Some(5), Some(2)).unwrap();
        assert_eq!(nan, ENCODING_NAN.to_vec());
    }

    #[test]
    fn test_decode_parts_into_matches_decode_to_string() {
        // Reconstructing the string from the parts must match the string
        // decoder, so both stay pinned to the same encoding semantics.
        let values = [
            "0",
            "1",
            "-1",
            "0.1",
            "-0.125",
            "3.30",
            "12000",
            "123.456",
            "-987654321.123456789",
            "0.000001",
            "999999999999999999999999999999999999999999999999999999999999999999999999999999",
            "10000000000000000000000000000000000000000000000000000000000000000000123",
        ];
        let mut digits = Vec::new();
        for value in values {
            let bytes = encode_decimal(value).unwrap();
            let (is_negative, exponent) = decode_parts_into(&bytes, &mut digits)
                .unwrap()
                .unwrap_or_else(|| panic!("finite value {value} decoded as special"));
            let formatted = format_decimal(is_negative, &digits, exponent).unwrap();
            assert_eq!(
                formatted,
                decode_to_string(&bytes).unwrap(),
                "value {value}"
            );
        }
    }

    #[test]
    fn test_decode_parts_into_reuses_buffer() {
        let mut digits = vec![9, 9, 9, 9, 9, 9, 9, 9];
        let bytes = encode_decimal("12.5").unwrap();
        let (is_negative, exponent) = decode_parts_into(&bytes, &mut digits).unwrap().unwrap();
        assert!(!is_negative);
        assert_eq!(exponent, 2);
        assert_eq!(digits, vec![1, 2, 5]);
    }

    #[test]
    fn test_decode_parts_into_zero_and_specials() {
        let mut digits = vec![7];
        let zero = encode_decimal("0").unwrap();
        assert_eq!(
            decode_parts_into(&zero, &mut digits).unwrap(),
            Some((false, 0))
        );
        assert!(digits.is_empty());

        for special in [ENCODING_NAN, ENCODING_POS_INFINITY, ENCODING_NEG_INFINITY] {
            assert_eq!(decode_parts_into(&special, &mut digits).unwrap(), None);
        }
    }
}
