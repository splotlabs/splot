// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Squared error of a GDF row at every `GdfPixScale` (§ 7.20.5).
//!
//! A GDF sample is `Clip1(lr + Round2Signed(err * scale, shift))`, and `err`
//! does not depend on the scale. Clamping errors to ±4096 leaves every
//! output unchanged. Even at scale one the correction already spans the
//! full sample range for all supported depths. Products then fit in `i16`.

use fearless_simd::{
    Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _, i16x8, i16x16, u16x8,
    u16x16, u32x8,
};

use super::{load_last_i16x16, load_last_u16x16};

const LANES: usize = 16;

/// The scalar reference of [`scale_sse_simd`].
#[cfg(test)]
pub(crate) fn scale_sse_scalar(
    (lr, err, src): (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    for x in 0..lr.len().min(err.len()).min(src.len()) {
        let (base, target) = (i32::from(lr[x]), i64::from(src[x]));
        let square = |sample: i32| (i64::from(sample) - target).pow(2) as u64;
        sums[0] += square(base);
        for scale in 1..=4 {
            let delta = splot_recon::math::round2_signed_i32(i32::from(err[x]) * scale, shift);
            let sample = (base + delta).clamp(0, i32::from(max));
            sums[scale as usize] += square(sample);
        }
    }
}

/// Adds squared errors for off and scales 1–4 over the shortest input row.
/// With `shift = 12 - BitDepth`, `lr` and `src` are at most `max`. Each
/// group sum fits in `u32` since `256 * 4095² < 2³²`.
pub(crate) fn scale_sse_simd(
    (lr, err, src): (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    const CHUNK: usize = 256;
    let len = lr.len().min(err.len()).min(src.len());
    super::encode_simd!(simd => {
        let mut x = 0;
        while x < len {
            let end = (x + CHUNK).min(len);
            let mut acc = [u32x8::splat(simd, 0); 5];
            while x + LANES <= end {
                add_scales(
                    &mut acc,
                    (
                        u16x16::from_slice(simd, &lr[x..x + LANES]).cast_signed(),
                        i16x16::from_slice(simd, &err[x..x + LANES]),
                        u16x16::from_slice(simd, &src[x..x + LANES]).cast_signed(),
                    ),
                    (shift, max),
                );
                x += LANES;
            }
            if x != end {
                let tail = if end - x == 8 {
                    let z = i16x8::splat(simd, 0);
                    let load = |row: &[u16]| {
                        u16x8::from_slice(simd, &row[x..end])
                            .cast_signed()
                            .combine(z)
                    };
                    (
                        load(lr),
                        i16x8::from_slice(simd, &err[x..end]).combine(z),
                        load(src),
                    )
                } else {
                    (
                        load_last_u16x16(simd, &lr[x..end]).cast_signed(),
                        load_last_i16x16(simd, &err[x..end]),
                        load_last_u16x16(simd, &src[x..end]).cast_signed(),
                    )
                };
                add_scales(&mut acc, tail, (shift, max));
                x = end;
            }
            for (sum, acc) in sums.iter_mut().zip(acc) {
                *sum += u64::from(acc.reduce_sum());
            }
        }
    });
}

/// Positive scales preserve the error sign. One less than half rounds
/// negative ties away from zero. At shift zero the bias is always zero.
#[expect(
    clippy::inline_always,
    reason = "keep both calls in the SIMD target scope"
)]
#[inline(always)]
fn add_scales<S: Simd>(
    acc: &mut [u32x8<S>; 5],
    (base, e, target): (i16x16<S>, i16x16<S>, i16x16<S>),
    (shift, max): (u32, u16),
) {
    let squares = |d: i16x16<S>| d.pairwise_dot_product(d).cast_unsigned();
    let e = e.clamp(-4096, 4096);
    let half = (1i16 << shift) >> 1;
    let bias = ((e >> 15) + half).max(0);
    acc[0] += squares(base - target);
    for scale in 1..=4 {
        let value = e * scale;
        let rounded = (value + bias) >> shift;
        let sample = (base + rounded).clamp(0, max as i16);
        acc[scale as usize] += squares(sample - target);
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    /// Rows of different lengths below `2^bits` and `err` in the table range.
    fn rows() -> impl Strategy<Value = (Vec<u16>, Vec<i16>, Vec<u16>, u32, u16)> {
        prop_oneof![Just(8u32), Just(10), Just(12)].prop_flat_map(|bits| {
            let max = ((1u32 << bits) - 1) as u16;
            (
                proptest::collection::vec(0..=max, 0..40),
                proptest::collection::vec(-60i16..=60, 0..40),
                proptest::collection::vec(0..=max, 0..40),
                Just(12 - bits),
                Just(max),
            )
        })
    }

    proptest! {
        #[test]
        fn simd_matches_scalar((lr, err, src, shift, max) in rows()) {
            let (mut simd, mut scalar) = ([3u64; 5], [3u64; 5]);
            scale_sse_simd((&lr, &err, &src), (shift, max), &mut simd);
            scale_sse_scalar((&lr, &err, &src), (shift, max), &mut scalar);
            prop_assert_eq!(simd, scalar);
        }
    }

    #[test]
    fn signed_ties_and_i16_extremes_match_scalar() {
        for (shift, max) in [(4, 255), (2, 1023), (0, 4095)] {
            let edges = [i16::MIN, -4097, -4096, 4096, 4097, i16::MAX];
            for error in edges.into_iter().chain([-8, -4, -2, -1, 1, 2, 4, 8]) {
                let rows = (&[max / 2; LANES][..], &[error; LANES][..], &[0; LANES][..]);
                let (mut simd, mut scalar) = ([0; 5], [0; 5]);
                scale_sse_simd(rows, (shift, max), &mut simd);
                scale_sse_scalar(rows, (shift, max), &mut scalar);
                assert_eq!(simd, scalar, "shift={shift}, error={error}");
            }
        }
    }

    #[test]
    fn full_scale_error_across_chunks() {
        let mut sums = [7; 5];
        let rows = (&[4095; 513][..], &[i16::MAX; 513][..], &[0; 513][..]);
        scale_sse_simd(rows, (0, 4095), &mut sums);
        assert_eq!(sums, [7 + 513 * 4095u64.pow(2); 5]);
    }

    /// `Round2Signed` rounds half away from zero; the GDF samples clip.
    #[test]
    fn scales_round_and_clip_like_the_decoder() {
        for (error, sample) in [(3, 129u64), (-3, 127), (2, 129), (-2, 127), (1, 128)] {
            let mut sums = [0; 5];
            scale_sse_simd((&[128], &[error], &[0]), (4, 255), &mut sums);
            assert_eq!(sums[4], sample.pow(2));
        }
        let mut sums = [0; 5];
        scale_sse_simd((&[250; 9], &[40; 9], &[255; 9]), (4, 255), &mut sums);
        assert_eq!(sums, [9 * 25, 9 * 4, 0, 0, 0]);
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for bits in [8u32, 10, 12] {
            let max = ((1u32 << bits) - 1) as u16;
            for len in tail_lengths(LANES).chain([255, 256, 257, 511, 512, 513]) {
                let lr = test_samples(len, bits, 1);
                let err: Vec<i16> = test_samples(len + 1, 16, 2)
                    .iter()
                    .map(|&e| e as i16)
                    .collect();
                let src = test_samples(len + 2, bits, 3);
                let (mut simd, mut scalar) = ([3u64; 5], [3u64; 5]);
                scale_sse_simd((&lr, &err, &src), (12 - bits, max), &mut simd);
                scale_sse_scalar((&lr, &err, &src), (12 - bits, max), &mut scalar);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
            }
        }
    }
}
