/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The parts of AK/StringConversions.cpp that the numeric conversions build on: decimal parsing as fast_float does
//! it, and the shortest decimal form of a double as fmt's Dragonbox computes it.

use crate::utf16::Utf16View;

/// AK::parse_number<double>(string, TrimWhitespace::No). AK parses with fast_float in its general format with a
/// leading plus allowed and no "inf" or "nan", and requires the whole string to be consumed. Both fast_float and
/// Rust's parser round correctly, so only the grammar has to be checked here.
pub fn parse_number_f64(code_units: &[u16]) -> Option<f64> {
    let result = parse_first_number_f64(code_units)?;
    (result.characters_parsed == code_units.len()).then_some(result.value)
}

/// AK::ParseFirstNumberResult<double>.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParseFirstNumberResult {
    pub value: f64,
    pub characters_parsed: usize,
}

fn decimal_digits_value<C: Copy + Into<u16>>(units: &[C], initial: u64) -> u64 {
    units.iter().fold(initial, |value, &unit| {
        value * 10 + u64::from(unit.into() - u16::from(b'0'))
    })
}

/// AK::parse_first_number<double>(string, TrimWhitespace::No): the longest prefix that fast_float parses, which has
/// to start the string. Out-of-range values become infinities and zeros, as AK lets them.
pub fn parse_first_number_f64(code_units: &[u16]) -> Option<ParseFirstNumberResult> {
    parse_decimal_prefix(code_units, parse_wide_ascii_f64)
}

pub(super) fn parse_first_number_from_view(view: Utf16View<'_>) -> Option<ParseFirstNumberResult> {
    match view {
        Utf16View::Ascii(bytes) | Utf16View::Latin1(bytes) => parse_decimal_prefix(bytes, parse_ascii_f64),
        Utf16View::Utf16(units) => parse_first_number_f64(units),
    }
}

fn parse_decimal_prefix<C: Copy + Into<u16>>(
    code_units: &[C],
    parse_long_decimal: impl FnOnce(&[C]) -> Option<f64>,
) -> Option<ParseFirstNumberResult> {
    let is_digit_at = |index: usize| {
        code_units
            .get(index)
            .is_some_and(|&code_unit| is_ascii_digit(code_unit.into()))
    };
    let is_at = |index: usize, character: u8| {
        code_units
            .get(index)
            .is_some_and(|&unit| unit.into() == u16::from(character))
    };

    let negative = is_at(0, b'-');
    let mut index = 0;
    if negative || is_at(0, b'+') {
        index += 1;
    }

    let integer_start = index;
    while is_digit_at(index) {
        index += 1;
    }
    let integer = &code_units[integer_start..index];

    let fraction = if is_at(index, b'.') {
        index += 1;
        let fraction_start = index;
        while is_digit_at(index) {
            index += 1;
        }
        &code_units[fraction_start..index]
    } else {
        &[]
    };

    let digit_count = integer.len() + fraction.len();
    if digit_count == 0 {
        return None;
    }

    let mut exponent = Some(0);
    if is_at(index, b'e') || is_at(index, b'E') {
        let exponent_marker = index;
        index += 1;
        let exponent_negative = is_at(index, b'-');
        if exponent_negative || is_at(index, b'+') {
            index += 1;
        }
        let exponent_start = index;
        while is_digit_at(index) {
            index += 1;
        }
        // fast_float stops before an exponent marker that has no digits, which leaves the string partially consumed.
        if index == exponent_start {
            index = exponent_marker;
        } else {
            let digits = &code_units[exponent_start..index];
            exponent = (digits.len() <= 2).then(|| {
                let magnitude = decimal_digits_value(digits, 0) as i32;
                if exponent_negative { -magnitude } else { magnitude }
            });
        }
    }

    if digit_count <= 16
        && let Some(exponent) = exponent
    {
        const POWERS_OF_TEN: [f64; 16] = [
            1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
        ];
        let scale = fraction.len() as i32 - exponent;
        if let Some(&factor) = POWERS_OF_TEN.get(scale.unsigned_abs() as usize) {
            let mantissa = decimal_digits_value(fraction, decimal_digits_value(integer, 0));
            if mantissa <= (1 << 53) {
                // The operands are exactly representable as f64. Multiplication or division rounds once.
                let value = mantissa as f64;
                let value = match scale.cmp(&0) {
                    core::cmp::Ordering::Less => value * factor,
                    core::cmp::Ordering::Equal => value,
                    core::cmp::Ordering::Greater => value / factor,
                };
                return Some(ParseFirstNumberResult {
                    value: if negative { -value } else { value },
                    characters_parsed: index,
                });
            }
        }
    }

    Some(ParseFirstNumberResult {
        value: parse_long_decimal(&code_units[..index])?,
        characters_parsed: index,
    })
}

fn parse_ascii_f64(text: &[u8]) -> Option<f64> {
    core::str::from_utf8(text).ok()?.parse::<f64>().ok()
}

fn parse_wide_ascii_f64(code_units: &[u16]) -> Option<f64> {
    // The prefix is ASCII: a sign, digits, a point and an exponent.
    let mut text = [0; 64];
    if code_units.len() <= text.len() {
        for (byte, &code_unit) in text.iter_mut().zip(code_units) {
            *byte = code_unit as u8;
        }
        parse_ascii_f64(&text[..code_units.len()])
    } else {
        parse_ascii_f64(&code_units.iter().map(|&code_unit| code_unit as u8).collect::<Vec<_>>())
    }
}

fn is_ascii_digit(code_unit: u16) -> bool {
    (u16::from(b'0')..=u16::from(b'9')).contains(&code_unit)
}

const DOUBLE_MANTISSA_BITS: u32 = 52;
const DOUBLE_EXPONENT_BIAS: i32 = 1023;

/// The exact value of a finite double, significand × 2^exponent, from the fields AK::FloatExtractor exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinaryDecomposition {
    pub significand: u64,
    pub exponent: i32,
}

pub fn decompose_double(number: f64) -> BinaryDecomposition {
    let bits = number.to_bits();
    let extracted_exponent = ((bits >> DOUBLE_MANTISSA_BITS) & 0x7ff) as i32;
    let extracted_mantissa = bits & ((1 << DOUBLE_MANTISSA_BITS) - 1);

    if extracted_exponent == 0 {
        BinaryDecomposition {
            significand: extracted_mantissa,
            exponent: 1 - DOUBLE_EXPONENT_BIAS - DOUBLE_MANTISSA_BITS as i32,
        }
    } else {
        BinaryDecomposition {
            significand: extracted_mantissa | (1 << DOUBLE_MANTISSA_BITS),
            exponent: extracted_exponent - DOUBLE_EXPONENT_BIAS - DOUBLE_MANTISSA_BITS as i32,
        }
    }
}

pub use ak::DecimalExponentialForm;

/// AK::convert_to_decimal_exponential_form, which runs zmij: the fewest significant decimal digits that
/// round back to the value under round-to-nearest-even, and among those the candidate closest to the value, ties
/// going to the even candidate. The fraction has no trailing zeros.
pub fn convert_to_decimal_exponential_form(value: f64) -> DecimalExponentialForm {
    debug_assert!(value.is_finite());

    if value == 0.0 {
        return DecimalExponentialForm {
            sign: value.is_sign_negative(),
            fraction: 0,
            exponent: 0,
        };
    }
    ak::convert_to_decimal_exponential_form(value, ak::RemoveTrailingZeroes::Yes)
}
