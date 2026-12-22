// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 4.8 mathematical functions shared across crates.

macro_rules! round2 {
    ($ty:ty, $round:ident) => {
        /// AV2 § 4.8 `Round2(value, n)`.
        #[inline]
        pub const fn $round(value: $ty, n: u32) -> $ty {
            if n == 0 {
                return value;
            }
            let half = value.unbounded_shr(n - 1);
            (half >> 1) + (half & 1)
        }
    };
}

round2!(u64, round2_unsigned);
round2!(i32, round2_i32);
/// AV2 § 4.8 `Round2(value, n)`. Biasing by 2⁶³ lets the same unsigned
/// rounding handle both signs. Remove the scaled bias after rounding.
#[inline]
pub const fn round2(value: i64, n: u32) -> i64 {
    if n == 0 {
        return value;
    }
    if n >= 64 {
        return 0;
    }
    let biased = (value as u64) ^ (1u64 << 63);
    round2_unsigned(biased, n).wrapping_sub(1u64 << (63 - n)) as i64
}

macro_rules! round2_signed {
    ($ty:ty, $signed:ident) => {
        /// AV2 § 4.8 `Round2Signed(value, n)`. A negative tie keeps the arithmetic shift.
        #[inline]
        pub const fn $signed(value: $ty, n: u32) -> $ty {
            if n == 0 {
                return value;
            }
            if n >= <$ty>::BITS {
                return -((n == <$ty>::BITS && value == <$ty>::MIN) as $ty);
            }
            let mask = !(-1 << n);
            let tie = (mask >> 1) + (value < 0) as $ty;
            (value >> n) + (value & mask > tie) as $ty
        }
    };
}

round2_signed!(i32, round2_signed_i32);
round2_signed!(i64, round2_signed);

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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rounding_handles_both_signs_and_every_shift() {
        for value in [63, 64, 192, 1023, 1024, 2048] {
            for v in [value, -value] {
                for n in [7, 11] {
                    let half = 1 << (n - 1);
                    assert_eq!(round2(v, n), (v + half) >> n);
                    assert_eq!(round2_signed(v, n), v.signum() * ((v.abs() + half) >> n));
                }
            }
        }
        for n in (0..=128).chain([200, u32::MAX]) {
            let rounded = |v: i128| match n {
                0 => v,
                1..=64 => (v + (1i128 << (n - 1))) >> n,
                _ => 0,
            };
            let extremes = [
                i64::MIN,
                i64::MIN + 1,
                i32::MIN as i64,
                i32::MAX as i64,
                i64::MAX,
            ];
            for v in extremes.into_iter().chain(-257..=257) {
                let signed = |v: i128| v.signum() * rounded(v.abs());
                let x = v as i32;
                assert_eq!(round2(v, n), rounded(v as i128) as i64);
                assert_eq!(round2_signed(v, n), signed(v as i128) as i64);
                assert_eq!(round2_i32(x, n), rounded(x as i128) as i32);
                assert_eq!(round2_signed_i32(x, n), signed(x as i128) as i32);
                assert_eq!(
                    round2_unsigned(v as u64, n),
                    rounded(v as u64 as i128) as u64
                );
            }
        }
    }

    #[test]
    fn clipping_includes_both_bounds() {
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
