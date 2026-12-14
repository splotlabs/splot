// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 4.8 mathematical functions shared across crates.

const fn round2_i128(value: i128, n: u32) -> i128 {
    if n == 0 {
        value
    } else if n >= i128::BITS {
        0
    } else {
        (value + (1i128 << (n - 1))) >> n
    }
}
/// AV2 § 4.8 `Round2(value, n)`.
#[inline]
pub const fn round2(value: i64, n: u32) -> i64 {
    round2_i128(value as i128, n) as i64
}
/// AV2 § 4.8 `Round2Signed(value, n)`.
#[inline]
pub const fn round2_signed(value: i64, n: u32) -> i64 {
    let w = value as i128;
    let r = round2_i128(if w < 0 { -w } else { w }, n);
    (if w < 0 { -r } else { r }) as i64
}
/// AV2 § 4.8 `Round2` for `i32` codec values.
#[inline]
pub const fn round2_i32(value: i32, n: u32) -> i32 {
    if n == 0 {
        value
    } else if n >= i32::BITS {
        0
    } else {
        (value >> n) + (((value as u32) & ((1u32 << n) - 1)) >= (1u32 << (n - 1))) as i32
    }
}
/// AV2 § 4.8 `Round2Signed` for `i32` codec values.
#[inline]
pub const fn round2_signed_i32(value: i32, n: u32) -> i32 {
    if n == 0 {
        return value;
    }
    let mag = value.unsigned_abs();
    let r = if n < u32::BITS {
        (mag >> n) + ((mag & ((1u32 << n) - 1)) >= (1u32 << (n - 1))) as u32
    } else if n == u32::BITS && mag >= (1u32 << (u32::BITS - 1)) {
        1
    } else {
        0
    };
    if value < 0 { -(r as i32) } else { r as i32 }
}
/// AV2 § 4.8 `Clip3(low, high, value)`.
#[inline]
pub const fn clip3(low: i64, high: i64, value: i64) -> i64 {
    if value < low {
        low
    } else if value > high {
        high
    } else {
        value
    }
}
/// AV2 § 4.8 `Round2(value, n)` for unsigned values, total for every shift.
#[inline]
pub const fn round2_unsigned(value: u64, n: u32) -> u64 {
    round2_i128(value as i128, n) as u64
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round2_rounds_toward_negative_infinity() {
        for (v, n, exp) in [
            (5, 0, 5),
            (-5, 0, -5),
            (0, 11, 0),
            (1024, 11, 1),
            (1023, 11, 0),
            (-1024, 11, 0),
            (-2048, 11, -1),
            (i64::MAX, 0, i64::MAX),
            (i64::MAX, 1, 1 << 62),
            (i64::MIN, 1, -(1 << 62)),
            (0, 64, 0),
            (i64::MAX, 200, 0),
            (-1, 128, 0),
            (-1, 200, 0),
        ] {
            assert_eq!(round2(v, n), exp);
        }
    }
    #[test]
    fn round2_signed_matches_spec_for_both_signs() {
        for (v, n, exp) in [
            (0, 7, 0),
            (64, 7, 1),
            (63, 7, 0),
            (-64, 7, -1),
            (-63, 7, 0),
            (192, 7, 2),
            (-192, 7, -2),
            (i64::MIN, 0, i64::MIN),
            (i64::MIN, 1, -(1 << 62)),
        ] {
            assert_eq!(round2_signed(v, n), exp);
        }
        let _ = (round2_signed(i64::MIN, 7), round2_signed(i64::MAX, 7));
        assert_eq!(
            (
                round2_i32(i32::MAX, 1),
                round2_i32(i32::MIN, 1),
                round2_i32(i32::MAX, 32)
            ),
            (1 << 30, -(1 << 30), 0)
        );
        assert_eq!(
            (
                round2_signed_i32(i32::MIN, 0),
                round2_signed_i32(i32::MIN, 1),
                round2_signed_i32(i32::MIN, 32),
                round2_signed_i32(i32::MAX, 32),
                round2_signed_i32(i32::MIN, 33)
            ),
            (i32::MIN, -(1 << 30), -1, 0, 0)
        );
        for (lo, hi, v, exp) in [
            (0, 10, -1, 0),
            (0, 10, 0, 0),
            (0, 10, 5, 5),
            (0, 10, 10, 10),
            (0, 10, 11, 10),
            (-5, 5, -9, -5),
        ] {
            assert_eq!(clip3(lo, hi, v), exp);
        }
    }
}
