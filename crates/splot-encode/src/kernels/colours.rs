// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distinct sample values and the range of a block, the statistics that
//! tell screen content from camera content, and the nearest palette color of
//! each sample.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdInt as _, SimdMask as _, SimdNarrow as _, SimdSplit as _,
    SimdWiden as _, i8x32, i16x32, mask8x32, mask16x16, u8x32, u16x16, u16x32, u32x8, u32x16,
    u64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::ReconSample;

use super::{lanes32, last_group, store_last};

/// The most distinct values tracked by the screen detector.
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

/// The range of an 8×8 block and its distinct count capped at `limit + 1`.
/// Uses signed min and max on biased samples so SSE2 can compare words.
/// Returns `limit + 1` for ranges below `minimum` or more than `limit` occupied
/// buckets. Collisions only reduce the bucket count, so other blocks need an exact count.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn screen_block<S: Simd, T: ReconSample>(
    simd: S,
    block: &[T],
    stride: usize,
    limit: usize,
    minimum: u16,
) -> (usize, u16) {
    let limit = limit.min(MAX_COLOURS - 1);
    let rows = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| super::distortion::load8x2(simd, &block[i * 2 * stride..], stride),
    );
    let [a, b, c, d] = rows;
    let [sa, sb, sc, sd] = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| (rows[i] ^ 0x8000).cast_signed(),
    );
    let lo = sa.min(sb).min(sc.min(sd)).reduce_min();
    let hi = sa.max(sb).max(sc.max(sd)).reduce_max();
    let range = hi.wrapping_sub(lo) as u16;
    if range < minimum {
        return (limit + 1, range);
    }
    let empty = mask16x16::from_bitmask(simd, 0);
    if ((a ^ b) | (a ^ c) | (a ^ d)).simd_eq(0).all_true() {
        return (discover(a, empty, 0, limit, |_, _| {}), range);
    }
    let signature = {
        #[inline(always)]
        |v: u16x16<S>| {
            let (lo, hi) = ((v ^ (v >> 4)) & 31).widen();
            let bit = {
                #[inline(always)]
                |index: u32x8<S>| simd.shlv_u32x8(u32x8::splat(simd, 1), index)
            };
            bit(lo) | bit(hi)
        }
    };
    let bits = signature(a) | signature(b) | signature(c) | signature(d);
    let (lo, hi) = bits.bitcast::<u64x4<_>>().split();
    let pairs = lo | hi;
    let both = pairs[0] | pairs[1];
    let buckets = (both | (both >> 32)) as u32;
    if buckets.count_ones() as usize > limit {
        return (limit + 1, range);
    }
    let (mut mb, mut mc, mut md) = (empty, empty, empty);
    let count = discover(
        a,
        empty,
        0,
        limit,
        #[inline(always)]
        |_, value| {
            mb |= b.simd_eq(value);
            mc |= c.simd_eq(value);
            md |= d.simd_eq(value);
        },
    );
    let count = discover(
        b,
        mb,
        count,
        limit,
        #[inline(always)]
        |_, value| {
            mc |= c.simd_eq(value);
            md |= d.simd_eq(value);
        },
    );
    let count = discover(
        c,
        mc,
        count,
        limit,
        #[inline(always)]
        |_, value| md |= d.simd_eq(value),
    );
    (discover(d, md, count, limit, |_, _| {}), range)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn discover<S: Simd>(
    v: u16x16<S>,
    seen: mask16x16<S>,
    mut count: usize,
    limit: usize,
    mut visit: impl FnMut(usize, u16),
) -> usize {
    let mut missing = !lane_byte_mask(seen);
    while missing != 0 && count <= limit {
        let next = v[(missing.trailing_zeros() >> 1) as usize];
        visit(count, next);
        count += 1;
        missing &= !lane_byte_mask(v.simd_eq(next));
    }
    count
}

#[cfg(test)]
pub(crate) fn colours_simd<T: ReconSample>(block: &[T], limit: usize) -> (usize, u16) {
    super::encode_simd!(simd => colours_kernel(simd, block, limit))
}

#[cfg(test)]
#[inline(always)]
fn colours_kernel<S: Simd, T: ReconSample>(simd: S, block: &[T], limit: usize) -> (usize, u16) {
    use super::{fresh_lanes, load_last16};
    let limit = limit.min(MAX_COLOURS - 1);
    if block.len() == 64 {
        return screen_block(simd, block, 8, limit, 0);
    }
    let mut packs = block.chunks(16).map(
        #[inline(always)]
        |row| {
            if let Some(full) = row.first_chunk() {
                return T::lanes(simd, full);
            }
            let keep = u16x16::load_array(simd, fresh_lanes(row.len()));
            (load_last16(simd, row) & keep) | (u16x16::splat(simd, row[0].to_u16()) & !keep)
        },
    );
    let Some(a) = packs.next() else { return (0, 0) };
    let (mut lo, mut hi) = (a, a);
    let mut palette = [0; MAX_COLOURS];
    let mut count = 0;
    for v in core::iter::once(a).chain(packs) {
        lo = lo.min(v);
        hi = hi.max(v);
        let mut seen = mask16x16::from_bitmask(simd, 0);
        for &value in &palette[..count] {
            seen |= v.simd_eq(value);
        }
        count = discover(
            v,
            seen,
            count,
            limit,
            #[inline(always)]
            |i, value| palette[i] = value,
        );
    }
    (count, hi.reduce_max() - lo.reduce_min())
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

/// Count occupied 8-bit bins in the complete 10-bit histogram. Signed
/// saturation preserves zero versus nonzero even for counts above 255.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn coarse_colours<S: Simd>(simd: S, counts: &[u32]) -> usize {
    let mut total = u32x16::splat(simd, 0);
    for row in counts.as_chunks::<64>().0 {
        let lanes = |i| u32x16::from_slice(simd, &row[i..i + 16]).cast_signed();
        let lo = lanes(0).saturating_narrow(lanes(16));
        let hi = lanes(32).saturating_narrow(lanes(48));
        let bins = lo.saturating_narrow(hi).bitcast::<u32x16<S>>();
        total -= bins.simd_ne(0).to_vector().cast_unsigned();
    }
    total.reduce_sum() as usize
}

/// Add lengths of equal-color runs to the histogram, recording each new
/// color once. Bit i marks the last sample of a run.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn colour_runs<S: Simd>(
    simd: S,
    block: &[u16],
    counts: &mut [u32],
    runs: &mut Vec<(u32, u16)>,
    coarse_limit: Option<usize>,
) -> usize {
    if block.is_empty() {
        return 0;
    }
    let mut start = 0;
    let mut add = {
        #[inline(always)]
        |base: usize, mut ends: u32| {
            while ends != 0 {
                let last = base + ends.trailing_zeros() as usize;
                ends &= ends - 1;
                let value = block[last];
                let count = &mut counts[usize::from(value)];
                if *count == 0 {
                    runs.push((0, value));
                }
                *count += (last + 1 - start) as u32;
                start = last + 1;
            }
        }
    };
    let mut pos = 0;
    while pos + 32 < block.len() {
        let a = u16x32::from_slice(simd, &block[pos..][..32]);
        let b = u16x32::from_slice(simd, &block[pos + 1..][..32]);
        add(pos, a.simd_ne(b).to_bitmask() as u32);
        pos += 32;
    }
    let last = u16x32::load_array_ref(simd, last_group(block, &mut [0; 32]));
    let edges = last.simd_ne(last.slide::<1>(last)).to_bitmask() as u32;
    add(pos, (edges | 1 << 31) >> (32 - (block.len() - pos)));
    let exact = runs.len();
    if let Some(limit) = coarse_limit
        && exact > limit
    {
        let distinct = coarse_colours(simd, counts);
        if distinct <= limit {
            return distinct.max(2);
        }
    }
    exact
}

/// Writes the index of the color nearest each sample; ties and equal colors
/// take the lower index.
#[cfg(test)]
pub(crate) fn nearest_scalar<T: ReconSample>(
    _: SimdBackend,
    samples: &[T],
    colors: &[u16],
    out: &mut [u8],
) {
    for (sample, out) in samples[..out.len()].iter().zip(out) {
        let distance = |&index: &usize| colors[index].abs_diff(sample.to_u16());
        *out = (0..colors.len()).min_by_key(distance).unwrap_or(0) as u8;
    }
}

/// [`nearest_scalar`] of at most eight ascending colors, 32 samples per step:
/// an index is the number of midpoints between neighbours that a sample is
/// above. The midpoint of equal colors is the one after them. Two colors have a
/// kernel of their own, which loads one midpoint and not all that there can be.
pub(crate) fn nearest_simd<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    colors: &[u16],
    out: &mut [u8],
) {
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
            Some(backend),
            samples,
            mids,
            out,
        )
    {
        return;
    }
    super::encode_simd!(Some(backend), simd => match mids {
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

    #[test]
    fn later_packs_share_colours_despite_bucket_collisions() {
        let mut block = [0u16; 64];
        block[16] = 34;
        block[32] = 68;
        block[48..51].copy_from_slice(&[34, 68, 102]);
        for limit in [2, 3, 4, 8] {
            assert_eq!(colours_simd(&block, limit), colours_scalar(&block, limit));
        }
    }

    #[test]
    fn screen_blocks_match_packed_samples() {
        for stride in [8, 9, 17] {
            for colours in [1, 2, 8, 9, 16, 64] {
                let mut data = [1023u16; 136];
                let block: [u16; 64] = core::array::from_fn(|i| {
                    let sample = ((i * 43) % colours) as u16 * 13;
                    data[i / 8 * stride + i % 8] = sample;
                    sample
                });
                let (count, range) = colours_scalar(&block, 8);
                for min in [0, range, range + 1] {
                    let measured =
                        crate::kernels::encode_simd!(simd=>screen_block(simd,&data,stride,8,min));
                    assert_eq!(measured, (if range < min { 9 } else { count }, range));
                }
            }
        }
    }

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
        let backend = crate::test_simd_backend();
        nearest_simd(backend, samples, colors, &mut indices[0][..len]);
        nearest_scalar(backend, samples, colors, &mut indices[1][..len]);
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
    fn coarse_histogram_keeps_only_the_high_eight_bits() {
        let mut counts = [0; 1024];
        for i in 0..1024 {
            let at = (i * 397) % 1024;
            counts[at] = [1, 256, 65_536, u32::MAX][i % 4];
            let expected = counts
                .chunks_exact(4)
                .filter(|c| c.iter().any(|&v| v != 0))
                .count();
            let got = crate::kernels::encode_simd!(simd => coarse_colours(simd, &counts));
            assert_eq!(got, expected);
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
            for len in tail_lengths(32) {
                let samples = test_samples(len, bits, 11);
                let mut expected = [0; 1024];
                for &value in &samples {
                    expected[usize::from(value)] += 1;
                }
                let mut counts = [0; 1024];
                let mut runs = Vec::new();
                crate::kernels::encode_simd!(simd => colour_runs(simd, &samples, &mut counts, &mut runs, None));
                assert_eq!(counts, expected);
                assert_eq!(runs.len(), expected.iter().filter(|&&c| c != 0).count());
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
