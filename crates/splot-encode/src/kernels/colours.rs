// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distinct sample values and the range of a block, the statistics that
//! tell screen content from camera content, and the nearest palette color of
//! each sample.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdInt as _, SimdMask as _, SimdNarrow as _, SimdSplit as _,
    i8x32, i16x32, mask8x32, mask16x16, u8x32, u16x16,
};
use splot_recon::ReconSample;

use super::{fresh_lanes, lanes32, last_group, load_last16, store_last};

/// The most distinct values [`colours_simd`] tracks.
pub(crate) const MAX_COLOURS: usize = 16;

/// `(min(distinct values, limit + 1), max - min)` of `block`, with `limit`
/// clamped to [`MAX_COLOURS`] - 1; `(0, 0)` for an empty block.
#[cfg(test)]
pub(crate) fn colours_scalar<T: ReconSample>(block: &[T], limit: usize) -> (usize, u16) {
    let limit = limit.min(MAX_COLOURS - 1);
    let mut seen = Vec::new();
    let samples = || block.iter().map(|sample| sample.to_u16());
    for sample in samples() {
        if seen.len() <= limit && !seen.contains(&sample) {
            seen.push(sample);
        }
    }
    let range = match (samples().min(), samples().max()) {
        (Some(low), Some(high)) => high - low,
        _ => 0,
    };
    (seen.len(), range)
}

/// [`colours_scalar`] in a single 16-lane pass for both range and distinct
/// values.
pub(crate) fn colours_simd<T: ReconSample>(block: &[T], limit: usize) -> (usize, u16) {
    super::encode_simd!(simd => colours_kernel(simd, block, limit))
}

/// Bit `2 * i` and `2 * i + 1` mirror lane `i` of a 16-lane mask so a byte
/// movemask extracts every lane in one vector instruction.
#[expect(
    clippy::inline_always,
    reason = "single-instruction movemask helper inside the colour-discovery loop"
)]
#[inline(always)]
fn lane_byte_mask<S: Simd>(mask: mask16x16<S>) -> u32 {
    mask8x32::from_vector(mask.to_vector().bitcast::<i8x32<S>>()).to_bitmask() as u32
}

#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn extract_missing<S: Simd, T: ReconSample>(
    v: u16x16<S>,
    lanes: &[T; 16],
    mut missing: u32,
    palette: &mut [u16; MAX_COLOURS],
    count: &mut usize,
    limit: usize,
) {
    while missing != 0 && *count <= limit {
        let next = lanes[(missing.trailing_zeros() >> 1) as usize].to_u16();
        palette[*count] = next;
        *count += 1;
        if *count <= limit {
            missing &= !lane_byte_mask(v.simd_eq(next));
        }
    }
}

#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn record_colours<S: Simd, T: ReconSample>(
    v: u16x16<S>,
    lanes: &[T; 16],
    palette: &mut [u16; MAX_COLOURS],
    count: &mut usize,
    limit: usize,
) {
    let mut known = v.simd_eq(palette[0]);
    for &color in &palette[1..*count] {
        known |= v.simd_eq(color);
    }
    extract_missing(v, lanes, !lane_byte_mask(known), palette, count, limit);
}

#[inline]
fn colours_kernel<S: Simd, T: ReconSample>(simd: S, block: &[T], limit: usize) -> (usize, u16) {
    let Some(first) = block.first().map(|first| first.to_u16()) else {
        return (0, 0);
    };
    let limit = limit.min(MAX_COLOURS - 1);
    let mut palette = [first; MAX_COLOURS];
    let mut count = 1;
    let (chunks, _) = block.as_chunks::<16>();
    let Some((first_chunk, rest)) = chunks.split_first() else {
        let keep = u16x16::load_array(simd, fresh_lanes(block.len()));
        let v = (load_last16(simd, block) & keep) | (u16x16::splat(simd, first) & !keep);
        if count <= limit {
            let lanes: [u16; 16] = *v;
            extract_missing(
                v,
                &lanes,
                !lane_byte_mask(v.simd_eq(first)),
                &mut palette,
                &mut count,
                limit,
            );
        }
        return (count, v.reduce_max() - v.reduce_min());
    };
    let v = T::lanes(simd, first_chunk);
    let (mut low, mut high) = (v, v);
    if count <= limit {
        extract_missing(
            v,
            first_chunk,
            !lane_byte_mask(v.simd_eq(first)),
            &mut palette,
            &mut count,
            limit,
        );
    }
    let mut idx = 0;
    while idx < rest.len() && count <= limit {
        let chunk = &rest[idx];
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
        record_colours(v, chunk, &mut palette, &mut count, limit);
        idx += 1;
    }
    for chunk in &rest[idx..] {
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
    }
    if !block.len().is_multiple_of(16)
        && let Some(chunk) = block.last_chunk::<16>()
    {
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
        if count <= limit {
            record_colours(v, chunk, &mut palette, &mut count, limit);
        }
    }
    (count, high.reduce_max() - low.reduce_min())
}

/// Writes the index of the color nearest each sample; ties and equal colors
/// take the lower index.
#[cfg(test)]
pub(crate) fn nearest_scalar<T: ReconSample>(samples: &[T], colors: &[u16], out: &mut [u8]) {
    for (sample, out) in samples[..out.len()].iter().zip(out) {
        let distance = |&index: &usize| colors[index].abs_diff(sample.to_u16());
        *out = (0..colors.len()).min_by_key(distance).unwrap_or(0) as u8;
    }
}

/// [`nearest_scalar`] of at most eight ascending colors, 32 samples per step:
/// an index is the number of midpoints between neighbours that a sample is
/// above. The midpoint of equal colors is the one after them. Two colors have a
/// kernel of their own, which loads one midpoint and not all that there can be.
pub(crate) fn nearest_simd<T: ReconSample>(samples: &[T], colors: &[u16], out: &mut [u8]) {
    debug_assert!(colors.is_sorted() && colors.len() <= 8);
    let samples = &samples[..out.len()];
    let mut mids = [i16::MAX as u16; 8];
    for (i, pair) in (0..7).zip(colors.windows(2)).rev() {
        mids[i] = if pair[0] == pair[1] {
            mids[i + 1]
        } else {
            pair[0].midpoint(pair[1])
        };
    }
    let mids = &mids[..colors.len().clamp(2, 8) - 1];
    if let Some(samples) = T::u16_slice(samples)
        && splot_recon::encode_v4::misc::colours_nearest_sorted_v4(
            crate::simd_backend(),
            samples,
            mids,
            out,
        )
    {
        return;
    }
    super::encode_simd!(simd => match mids {
        &[mid] => nearest_kernel(simd, samples, [mid], out),
        _ => nearest_kernel(simd, samples, mids, out),
    });
}

#[inline]
fn nearest_kernel<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    mids: impl AsRef<[u16]>,
    out: &mut [u8],
) {
    let indices = {
        #[inline(always)]
        |group: &[T; 32]| {
            if let Some(group) = T::u8_slice(group) {
                let v = (u8x32::from_slice(simd, group) ^ 0x80).cast_signed();
                let mut index = i8x32::splat(simd, 0);
                for &mid in mids.as_ref() {
                    index -= v
                        .simd_gt((mid.min(255) as u8 ^ 0x80).cast_signed())
                        .to_vector();
                }
                return index.cast_unsigned();
            }
            let v = lanes32(simd, group).cast_signed();
            let mut index = i16x32::splat(simd, 0);
            for &mid in mids.as_ref() {
                index -= v.simd_gt(mid.cast_signed()).to_vector();
            }
            let (lo, hi) = index.cast_unsigned().split();
            lo.relaxed_narrow(hi)
        }
    };
    for (group, out) in samples.as_chunks().0.iter().zip(out.as_chunks_mut().0) {
        indices(group).store_array(out);
    }
    if !out.len().is_multiple_of(32) {
        let last = indices(last_group(samples, &mut [T::default(); 32]));
        store_last(out, &last.into());
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, tail_lengths, test_rows, test_samples};
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Blocks of few or many values, skewed toward repeats, of odd
        /// lengths, for every limit.
        #[test]
        fn simd_matches_scalar(
            block in prop::collection::vec(prop_oneof![3 => 40u16..46, 1 => 0u16..1024], 0..80),
            limit in 0..2 * MAX_COLOURS,
        ) {
            prop_assert_eq!(colours_scalar(&block, limit), colours_simd(&block, limit));
            let block = bytes(&block);
            prop_assert_eq!(colours_scalar(&block, limit), colours_simd(&block, limit));
        }

        /// Every sample value against ascending colors, some of them equal.
        #[test]
        fn nearest_simd_matches_scalar(
            mut colors in prop::collection::vec(prop_oneof![90u16..100, 0u16..1024], 0..=8),
        ) {
            colors.sort_unstable();
            check_nearest(&(0..=255).collect::<Vec<u8>>(), &colors);
            check_nearest(&(0..=1023).collect::<Vec<u16>>(), &colors);
        }
    }

    fn check_nearest<T: ReconSample>(samples: &[T], colors: &[u16]) {
        let len = samples.len();
        let mut indices = [(); 2].map(|()| vec![99; len + GUARDS]);
        nearest_simd(samples, colors, &mut indices[0][..len]);
        nearest_scalar(samples, colors, &mut indices[1][..len]);
        assert_eq!(indices[0], indices[1], "{len} {} {colors:?}", T::TYPE_NAME);
    }

    #[test]
    fn nearest_simd_matches_scalar_at_every_length() {
        for len in tail_lengths(32) {
            for colors in [
                &[][..],
                &[7],
                &[0, 1023],
                &[3, 3, 90, 200, 255, 255, 600, 1023],
            ] {
                for [samples] in test_rows::<u8, 1>(len) {
                    check_nearest(&samples, colors);
                }
                for [samples] in test_rows::<u16, 1>(len) {
                    check_nearest(&samples, colors);
                }
            }
        }
    }

    #[test]
    fn counts_two_colours_of_a_text_edge() {
        let block: Vec<u16> = (0..64).map(|i| if i % 8 < 3 { 16 } else { 235 }).collect();
        assert_eq!(colours_simd(&block, 8), (2, 219));
        let ramp: Vec<u16> = (0..64).collect();
        assert_eq!(colours_simd(&ramp, 8), (9, 63));
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for bits in [8, 10] {
            for len in tail_lengths(16) {
                let samples = test_samples(len, bits, 11);
                for limit in [1, 7, MAX_COLOURS] {
                    let expected = colours_scalar(&samples, limit);
                    assert_eq!(colours_simd(&samples, limit), expected);
                    if bits == 8 {
                        assert_eq!(colours_simd(&bytes(&samples), limit), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn handles_extreme_samples_across_lanes_chunks_and_limits() {
        check_extremes::<u8>();
        check_extremes::<u16>();
    }

    fn check_extremes<T: ReconSample>() {
        let [zero, low, high, max] = [0, 10, 42, T::MAX_VALUE].map(|x| T::try_from_u16(x).unwrap());
        for pos in 0..16 {
            let mut one_chunk = [high; 16];
            one_chunk[pos] = max;
            for limit in 0..=MAX_COLOURS {
                assert_eq!(
                    colours_simd(&one_chunk, limit),
                    colours_scalar(&one_chunk, limit),
                    "one_chunk pos={pos} limit={limit}"
                );
            }
            let mut with_zero = one_chunk;
            with_zero[(pos + 1) % 16] = zero;
            for limit in 0..=MAX_COLOURS {
                assert_eq!(
                    colours_simd(&with_zero, limit),
                    colours_scalar(&with_zero, limit),
                    "with_zero pos={pos} limit={limit}"
                );
            }
        }
        let mut two_chunks = [low; 35];
        two_chunks[5] = max;
        two_chunks[21] = max;
        two_chunks[33] = zero;
        for first in [low, max, zero] {
            two_chunks[0] = first;
            for len in 0..=two_chunks.len() {
                for limit in 0..=MAX_COLOURS {
                    assert_eq!(
                        colours_simd(&two_chunks[..len], limit),
                        colours_scalar(&two_chunks[..len], limit),
                        "first={} len={len} limit={limit}",
                        first.to_u16()
                    );
                }
            }
        }
    }
}
