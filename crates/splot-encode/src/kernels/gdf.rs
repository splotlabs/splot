// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! GDF scale search and application (§ 7.20.5).
//!
//! A GDF sample is `Clip1(lr + Round2Signed(err * scale, shift))`, and `err`
//! is independent of scale. Search saturates products in `i16`. Applying a
//! scale (1–4) bounds errors to ±4096 first. Either limit still spans the
//! full sample range after the shift.

use fearless_simd::{Simd, SimdBase as _, SimdInt as _, i16x16, u16x16, u32x8};
use splot_recon::ReconSample;

use super::distortion::{SSE_BATCH, add_square_pairs, sum_pairs};
use super::{fresh_lanes, load_last_i16x16, load_last16};

const LANES: usize = 16;

/// The scalar reference of [`scale_sse_simd`].
#[cfg(test)]
pub(crate) fn scale_sse_scalar<T: ReconSample>(
    (lr, err, src): (&[T], &[i16], &[T]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    for x in 0..lr.len().min(err.len()).min(src.len()) {
        let (base, target) = (i32::from(lr[x].to_u16()), i64::from(src[x].to_u16()));
        let square = |sample: i32| (i64::from(sample) - target).pow(2) as u64;
        sums[0] += square(base);
        for scale in 1..=4 {
            let delta = splot_recon::math::round2_signed_i32(i32::from(err[x]) * scale, shift);
            let sample = (base + delta).clamp(0, i32::from(max));
            sums[scale as usize] += square(sample);
        }
    }
}

/// Adds squared errors for off and scales 1–4 over the shortest input row,
/// with `shift = 12 - BitDepth` and `lr` and `src` at most `max`.
#[cfg(test)]
pub(crate) fn scale_sse_simd<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    rows: (&[T], &[i16], &[T]),
    range: (u32, u16),
    sums: &mut [u64; 5],
) {
    scale_sse_simd_with::<T, true>(backend, rows, range, sums);
}

/// Adds squared errors over the shortest input row for scales 1–4, and
/// additionally for off (`sums[0]`) when `INCLUDE_OFF` is true.
pub(crate) fn scale_sse_simd_with<T: ReconSample, const INCLUDE_OFF: bool>(
    backend: Option<splot_core::simd::SimdBackend>,
    (lr, err, src): (&[T], &[i16], &[T]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    let len = lr.len().min(err.len()).min(src.len());
    let (lr, err, src) = (&lr[..len], &err[..len], &src[..len]);
    super::encode_simd!(backend, simd => {
        let batches = lr.chunks(SSE_BATCH).zip(err.chunks(SSE_BATCH)).zip(src.chunks(SSE_BATCH));
        for ((lr, err), src) in batches {
            let mut acc = [u32x8::splat(simd, 0); 5];
            let groups = lr.as_chunks().0.iter().zip(err.as_chunks().0).zip(src.as_chunks().0);
            for ((lr, err), src) in groups {
                let samples = [T::lanes(simd, lr), T::lanes(simd, src)];
                add_scales::<_, INCLUDE_OFF>(&mut acc, samples, i16x16::load_array_ref(simd, err), (shift, max));
            }
            if !lr.len().is_multiple_of(LANES) {
                let fresh = u16x16::load_array(simd, fresh_lanes(lr.len() % LANES));
                let samples = [lr, src].map(
                    #[inline(always)]
                    |row| load_last16(simd, row) & fresh,
                );
                let err = load_last_i16x16(simd, err) & fresh.cast_signed();
                add_scales::<_, INCLUDE_OFF>(&mut acc, samples, err, (shift, max));
            }
            let first = usize::from(!INCLUDE_OFF);
            for (sum, acc) in sums[first..].iter_mut().zip(&acc[first..]) {
                *sum += sum_pairs(*acc);
            }
        }
    });
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn apply_scale<S: Simd, T: ReconSample>(
    simd: S,
    samples: &mut [T],
    errors: &[i16],
    scale: u8,
    (shift, max): (u32, u16),
) {
    let apply = {
        #[inline(always)]
        |lr: u16x16<S>, err: i16x16<S>, dst: &mut [T; LANES]| {
            let value =
                err.max(-4096).min(4096) * i16::from(scale) + (err >> 15) + (1i16 << (shift - 1));
            let sample = (lr.cast_signed() + (value >> shift)).max(0).min(max as i16);
            super::motion::store16(sample.cast_unsigned(), dst);
        }
    };
    let (errors, rest) = errors[..samples.len()].as_chunks();
    let (rows, tail) = samples.as_chunks_mut();
    for (row, err) in rows.iter_mut().zip(errors) {
        apply(T::lanes(simd, row), i16x16::load_array_ref(simd, err), row);
    }
    if !tail.is_empty() {
        let mut buf = [T::default(); LANES];
        apply(
            load_last16(simd, tail),
            load_last_i16x16(simd, rest),
            &mut buf,
        );
        super::store_last(tail, &buf);
    }
}

/// Positive scales preserve the error sign. One less than half rounds
/// negative ties away from zero.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_scales<S: Simd, const INCLUDE_OFF: bool>(
    acc: &mut [u32x8<S>; 5],
    [lr, src]: [u16x16<S>; 2],
    err: i16x16<S>,
    (shift, max): (u32, u16),
) {
    if INCLUDE_OFF {
        acc[0] = add_square_pairs(acc[0], lr, src);
    }
    let (lr, half) = (lr.cast_signed(), (1i16 << shift) >> 1);
    let mut value = (err >> 15) + half;
    for acc in &mut acc[1..] {
        value = value.saturating_add(err);
        let sample = (lr + (value >> shift)).max(0).min(max as i16);
        *acc = add_square_pairs(*acc, sample.cast_unsigned(), src);
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    /// The shift and the largest sample of the depth that fills `T`.
    fn params<T: ReconSample>() -> (u32, u16) {
        if T::MAX_VALUE == 255 {
            (4, 255)
        } else {
            (2, 1023)
        }
    }

    /// Both forms on rows of three lengths: samples of `T` and errors of
    /// `error_bits` bits.
    fn check<T: ReconSample>(len: usize, error_bits: u32, seed: u32) {
        let (shift, max) = params::<T>();
        let samples = |len, seed| -> Vec<T> {
            let samples = test_samples(len, 12 - shift, seed).into_iter();
            samples.map(|x| T::try_from_u16(x).unwrap()).collect()
        };
        let (lr, src) = (samples(len, seed), samples(len + 2, seed ^ 3));
        let err: Vec<_> = test_samples(len + 1, error_bits, seed ^ 2)
            .iter()
            .map(|&e| (e as i16).wrapping_sub((1i32 << (error_bits - 1)) as i16))
            .collect();
        let (mut simd, mut simd_no_off, mut scalar) = ([3u64; 5], [9u64; 5], [3u64; 5]);
        scale_sse_simd(
            crate::simd_backend(),
            (&lr, &err, &src),
            (shift, max),
            &mut simd,
        );
        scale_sse_simd_with::<T, false>(
            crate::simd_backend(),
            (&lr, &err, &src),
            (shift, max),
            &mut simd_no_off,
        );
        scale_sse_scalar((&lr, &err, &src), (shift, max), &mut scalar);
        assert_eq!(simd, scalar, "{max}, {len} samples");
        assert_eq!(simd_no_off[0], 9, "{max}, {len} samples");
        assert_eq!(
            simd_no_off[1..].iter().map(|s| s - 6).collect::<Vec<_>>(),
            scalar[1..],
            "{max}, {len} samples no-off"
        );
        for scale in 1..=4 {
            let mut out = lr.clone();
            super::super::encode_simd!(simd=> apply_scale(simd,&mut out,&err,scale,(shift,max)));
            let mut sums = [0; 5];
            scale_sse_scalar((&lr, &err, &out), (shift, max), &mut sums);
            assert_eq!(
                sums[usize::from(scale)],
                0,
                "{max}, {len} samples, scale {scale}"
            );
        }
    }

    proptest! {
        #[test]
        fn simd_matches_scalar(len in 0usize..80, error_bits in 2u32..=16, seed in any::<u32>()) {
            check::<u8>(len, error_bits, seed);
            check::<u16>(len, error_bits, seed);
        }
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for len in tail_lengths(LANES) {
            for error_bits in [7, 16] {
                check::<u8>(len, error_bits, len as u32);
                check::<u16>(len, error_bits, len as u32);
            }
        }
    }

    #[test]
    fn signed_ties_and_i16_extremes_match_scalar() {
        fn check<T: ReconSample>(error: i16) {
            let (shift, max) = params::<T>();
            let sample = |x| [T::try_from_u16(x).unwrap(); LANES];
            for (lr, src) in [(max / 2, 0), (0, max), (max, 0)] {
                let rows = (&sample(lr)[..], &[error; LANES][..], &sample(src)[..]);
                let (mut simd, mut scalar) = ([0; 5], [0; 5]);
                scale_sse_simd(crate::simd_backend(), rows, (shift, max), &mut simd);
                scale_sse_scalar(rows, (shift, max), &mut scalar);
                assert_eq!(simd, scalar, "shift={shift}, error={error}");
            }
        }
        let edges = [i16::MIN, -8193, -8192, 8191, 8192, i16::MAX];
        for error in edges.into_iter().chain(-9..=9) {
            check::<u8>(error);
            check::<u16>(error);
        }
    }

    #[test]
    fn full_scale_error_across_batches() {
        let len = SSE_BATCH + 17;
        let mut sums = [7; 5];
        let (lr, err, src) = (vec![1023u16; len], vec![i16::MAX; len], vec![0; len]);
        scale_sse_simd(
            crate::simd_backend(),
            (&lr, &err, &src),
            (2, 1023),
            &mut sums,
        );
        assert_eq!(sums, [7 + len as u64 * 1023u64.pow(2); 5]);
    }

    /// `Round2Signed` rounds half away from zero; the GDF samples clip.
    #[test]
    fn scales_round_and_clip_like_the_decoder() {
        for (error, sample) in [(3, 129u64), (-3, 127), (2, 129), (-2, 127), (1, 128)] {
            let mut sums = [0; 5];
            scale_sse_simd(
                crate::simd_backend(),
                (&[128u8], &[error], &[0]),
                (4, 255),
                &mut sums,
            );
            assert_eq!(sums[4], sample.pow(2));
        }
        let mut sums = [0; 5];
        scale_sse_simd(
            crate::simd_backend(),
            (&[250u8; 9], &[40; 9], &[255; 9]),
            (4, 255),
            &mut sums,
        );
        assert_eq!(sums, [9 * 25, 9 * 4, 0, 0, 0]);
    }
}
