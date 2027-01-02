// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distinct sample values and the range of a block, the statistics that
//! tell screen content from camera content, and the nearest palette color of
//! each sample.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _,
    SimdMask as _, SimdNarrow as _, SimdSplit as _, SimdWiden as _, i8x32, i16x16, i16x32, i32x8,
    mask8x32, mask16x16, u8x16, u8x32, u16x16, u16x32, u32x8, u32x16, u64x4,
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
pub(super) fn colours_kernel<S: Simd, T: ReconSample>(
    simd: S,
    block: &[T],
    limit: usize,
) -> (usize, u16) {
    use super::{fresh_lanes, load_last16};
    let limit = limit.min(MAX_COLOURS - 1);
    if block.len() == 64 {
        return screen_block(simd, block, 8, limit, 0);
    }
    if block.is_empty() {
        return (0, 0);
    }
    let mut lo = u16x16::splat(simd, u16::MAX);
    let mut hi = u16x16::splat(simd, 0);
    let mut palette = [0; MAX_COLOURS];
    let mut count = 0;
    for row in block.chunks(16) {
        let v = if let Some(full) = row.first_chunk() {
            T::lanes(simd, full)
        } else {
            let keep = u16x16::load_array(simd, fresh_lanes(row.len()));
            (load_last16(simd, row) & keep) | (u16x16::splat(simd, row[0].to_u16()) & !keep)
        };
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

/// Returns `(flat_pairs, sharp_edges, low_contrast_step)` across the `56`
/// horizontal adjacent pairs in an `8x8` block.
#[inline(always)]
pub(crate) fn block_texture_stats<S: Simd, T: ReconSample>(
    simd: S,
    samples: &[T],
    stride: usize,
    scale: u32,
) -> (usize, usize, bool) {
    const VALID: [i16; 16] = [-1, -1, -1, -1, -1, -1, -1, 0, -1, -1, -1, -1, -1, -1, -1, 0];
    let valid = i16x16::load_array(simd, VALID);
    let flat_v = i16x16::splat(simd, 1i16 << scale);
    let sharp_v = i16x16::splat(simd, 16i16 << scale);
    let mut flat_acc = i16x16::splat(simd, 0);
    let mut sharp_acc = i16x16::splat(simd, 0);
    let mut max_diff = i16x16::splat(simd, 0);
    for y in [0, 2, 4, 6] {
        let r0 = super::motion::load8(simd, &samples[y * stride..]);
        let r1 = super::motion::load8(simd, &samples[(y + 1) * stride..]);
        let left = r0.combine(r1);
        let right = r0.slide::<1>(r0).combine(r1.slide::<1>(r1));
        let diff = (left.max(right) - left.min(right)).cast_signed();
        flat_acc -= diff.simd_le(flat_v).to_vector() & valid;
        sharp_acc -= diff.simd_ge(sharp_v).to_vector() & valid;
        max_diff = max_diff.max(diff & valid);
    }
    (
        flat_acc.reduce_sum() as usize,
        sharp_acc.reduce_sum() as usize,
        max_diff.reduce_max() >= (12i16 << scale),
    )
}

/// Per-line `(sum, sum_sq)` moments for up to 64 palette rows or columns.
pub(crate) type LineMoments = [(i128, i128); 64];

/// Exact `(sum, sum_sq)` of each onscreen row `0..rows` and (when `want_cols`)
/// each onscreen column `0..cols` of a palette block (`cols, rows <= 64`).
pub(crate) fn palette_line_moments(
    backend: SimdBackend,
    block: &[u16],
    w: usize,
    (cols, rows): (usize, usize),
    want_cols: bool,
) -> (LineMoments, LineMoments) {
    super::encode_simd!(Some(backend), simd => {
        let mut row_moments = [(0i128, 0i128); 64];
        let mut col_moments = [(0i128, 0i128); 64];
        let zero = u32x8::splat(simd, 0);
        let mut col_sum = [zero; 8];
        let mut col_sq = [zero; 8];
        let mut accum_chunk = {
            #[inline(always)]
            |g: usize, v: u16x16<_>, row_sum: &mut u32x8<_>, row_sq: &mut i32x8<_>| {
                *row_sum += v.pairwise_widening_add();
                let sv = v.cast_signed();
                *row_sq = super::distortion::add_products(*row_sq, sv, sv);
                if want_cols {
                    let (lo, hi) = v.widen();
                    col_sum[2 * g] += lo;
                    col_sum[2 * g + 1] += hi;
                    col_sq[2 * g] += lo * lo;
                    col_sq[2 * g + 1] += hi * hi;
                }
            }
        };
        for (r, out_row) in row_moments[..rows].iter_mut().enumerate() {
            let row = &block[r * w..r * w + cols];
            let (chunks, tail) = row.as_chunks::<16>();
            let mut row_sum = zero;
            let mut row_sq = i32x8::splat(simd, 0);
            for (g, chunk) in chunks.iter().enumerate() {
                accum_chunk(
                    g,
                    u16x16::load_array_ref(simd, chunk),
                    &mut row_sum,
                    &mut row_sq,
                );
            }
            if !tail.is_empty() {
                let mut pad = [0u16; 16];
                super::copy_short(&mut pad[..tail.len()], tail);
                accum_chunk(
                    chunks.len(),
                    u16x16::load_array(simd, pad),
                    &mut row_sum,
                    &mut row_sq,
                );
            }
            *out_row = (
                i128::from(row_sum.reduce_sum()),
                i128::from(row_sq.reduce_sum()),
            );
        }
        if want_cols {
            for g in 0..cols.div_ceil(16) {
                let s_lo: [u32; 8] = col_sum[2 * g].into();
                let s_hi: [u32; 8] = col_sum[2 * g + 1].into();
                let q_lo: [u32; 8] = col_sq[2 * g].into();
                let q_hi: [u32; 8] = col_sq[2 * g + 1].into();
                for lane in 0..8 {
                    let c0 = g * 16 + lane;
                    if c0 < cols {
                        col_moments[c0] = (i128::from(s_lo[lane]), i128::from(q_lo[lane]));
                    }
                    let c1 = c0 + 8;
                    if c1 < cols {
                        col_moments[c1] = (i128::from(s_hi[lane]), i128::from(q_hi[lane]));
                    }
                }
            }
        }
        (row_moments, col_moments)
    })
}

/// Builds the split low/high byte lookup tables for an up-to-8-color palette.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn palette_lut<S: Simd>(simd: S, colors: &[u16]) -> (u8x16<S>, u8x16<S>) {
    let mut lo = [0u8; 16];
    let mut hi = [0u8; 16];
    for (k, &c) in colors.iter().take(8).enumerate() {
        lo[k] = (c & 0xFF) as u8;
        hi[k] = (c >> 8) as u8;
    }
    (u8x16::load_array(simd, lo), u8x16::load_array(simd, hi))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn palette_reconstruct_16<S: Simd>(
    simd: S,
    idx: u8x16<S>,
    lut_lo: u8x16<S>,
    lut_hi: u8x16<S>,
) -> u16x16<S> {
    let r_lo = simd.swizzle_dyn_u8x16(lut_lo, idx);
    let r_hi = simd.swizzle_dyn_u8x16(lut_hi, idx);
    let (p0, p1) = r_lo.interleave(r_hi);
    p0.combine(p1).bitcast()
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn palette_indexed_sse_row_acc<S: Simd>(
    simd: S,
    mut acc: u32x8<S>,
    src: &[u16],
    idx: &[u8],
    lut_lo: u8x16<S>,
    lut_hi: u8x16<S>,
) -> u32x8<S> {
    let len = src.len().min(idx.len());
    let (s_chunks, s_tail) = src[..len].as_chunks::<16>();
    let (i_chunks, i_tail) = idx[..len].as_chunks::<16>();
    for (sc, ic) in s_chunks.iter().zip(i_chunks) {
        let s = u16x16::load_array_ref(simd, sc);
        let rec = palette_reconstruct_16(simd, u8x16::load_array_ref(simd, ic), lut_lo, lut_hi);
        acc = super::distortion::add_square_pairs(acc, s, rec);
    }
    if !s_tail.is_empty() {
        let s = u16x16::load_array_ref(simd, last_group(s_tail, &mut [0u16; 16]));
        let rec = palette_reconstruct_16(
            simd,
            u8x16::load_array_ref(simd, last_group(i_tail, &mut [0u8; 16])),
            lut_lo,
            lut_hi,
        );
        let keep = u16x16::load_array(simd, super::fresh_lanes(s_tail.len())).cast_signed();
        let diff = (s - rec).cast_signed() & keep;
        acc = super::distortion::add_products(acc.cast_signed(), diff, diff).cast_unsigned();
    }
    acc
}

/// Sum of squared errors between `src` and `colors[idx[k]]` for one line.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn palette_indexed_sse_row<S: Simd>(
    simd: S,
    src: &[u16],
    idx: &[u8],
    lut_lo: u8x16<S>,
    lut_hi: u8x16<S>,
) -> u64 {
    let acc = palette_indexed_sse_row_acc(simd, u32x8::splat(simd, 0), src, idx, lut_lo, lut_hi);
    super::distortion::sum_pairs(acc)
}

/// Sum of squared errors between `block` and `colors[work[r * w + c]]` over `rows x cols`.
pub(crate) fn palette_indexed_sse(
    backend: SimdBackend,
    block: &[u16],
    work: &[u8],
    w: usize,
    (cols, rows): (usize, usize),
    colors: &[u16],
) -> u64 {
    super::encode_simd!(Some(backend), simd => {
        let (lut_lo, lut_hi) = palette_lut(simd, colors);
        let mut acc = u32x8::splat(simd, 0);
        for r in 0..rows {
            let base = r * w;
            acc = palette_indexed_sse_row_acc(
                simd,
                acc,
                &block[base..base + cols],
                &work[base..base + cols],
                lut_lo,
                lut_hi,
            );
        }
        super::distortion::sum_pairs(acc)
    })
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
            crate::sort_small(&mut colors);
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

    fn block_texture_stats_scalar<T: ReconSample>(
        samples: &[T],
        stride: usize,
        scale: u32,
    ) -> (usize, usize, bool) {
        let (flat_t, sharp_t, step_t) = (1u16 << scale, 16u16 << scale, 12u16 << scale);
        let (mut flat, mut sharp, mut step) = (0usize, 0usize, false);
        for r in 0..8 {
            for pair in samples[r * stride..r * stride + 8].windows(2) {
                let d = pair[0].to_u16().abs_diff(pair[1].to_u16());
                flat += usize::from(d <= flat_t);
                sharp += usize::from(d >= sharp_t);
                step |= d >= step_t;
            }
        }
        (flat, sharp, step)
    }

    fn check_texture_stats<T: ReconSample>(scale: u32) {
        let backend = Some(crate::test_simd_backend());
        let max_v = if scale == 0 { 255u16 } else { 1023u16 };
        let thresh_diffs = [
            0u16,
            (1u16 << scale) - 1,
            1u16 << scale,
            (1u16 << scale) + 1,
            (12u16 << scale) - 1,
            12u16 << scale,
            (12u16 << scale) + 1,
            (16u16 << scale) - 1,
            16u16 << scale,
            (16u16 << scale) + 1,
            max_v,
        ];
        for stride in [8usize, 9, 17] {
            let tight_len = 7 * stride + 8;
            for case in 0..=thresh_diffs.len() + 3 {
                let mut buf = vec![T::try_from_u16(0).unwrap(); tight_len];
                for r in 0..8 {
                    for c in 0..8 {
                        let v = if case < thresh_diffs.len() {
                            if r == 3 && c == 4 {
                                thresh_diffs[case]
                            } else if r == 7 && c == 7 {
                                max_v
                            } else {
                                0
                            }
                        } else if case == thresh_diffs.len() {
                            0
                        } else if case == thresh_diffs.len() + 1 {
                            max_v
                        } else if case == thresh_diffs.len() + 2 {
                            if (r + c) & 1 == 0 { 0 } else { max_v }
                        } else {
                            ((r * 73 + c * 29 + stride * 11) as u16) % (max_v + 1)
                        };
                        buf[r * stride + c] = T::try_from_u16(v).unwrap();
                    }
                }
                let expected = block_texture_stats_scalar(&buf, stride, scale);
                let got = super::super::encode_simd!(backend, simd => {
                    block_texture_stats(simd, &buf, stride, scale)
                });
                assert_eq!(got, expected, "scale={scale} stride={stride} case={case}");
            }
        }
    }

    #[test]
    fn block_texture_stats_matches_scalar() {
        check_texture_stats::<u8>(0);
        check_texture_stats::<u16>(2);
    }

    #[test]
    fn palette_moments_and_indexed_sse_match_scalar() {
        let backend = crate::test_simd_backend();
        let widths = [1usize, 3, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64];
        for &cols in &widths {
            let w = cols.next_power_of_two().clamp(8, 64);
            for rows in [1usize, 7, 16, 31, 32, 64] {
                let h = rows.next_power_of_two().clamp(8, 64);
                for (bits, mode) in [(8u32, 0u8), (10, 0), (8, 1), (10, 1), (10, 2)] {
                    let peak = (1u16 << bits) - 1;
                    let block: Vec<u16> = (0..w * h)
                        .map(|i| match mode {
                            0 => ((i * 131 + i / w * 53 + 17) as u16) & peak,
                            1 => {
                                if i & 1 == 0 {
                                    0
                                } else {
                                    peak
                                }
                            }
                            _ => peak,
                        })
                        .collect();
                    for want_cols in [false, true] {
                        let (got_r, got_c) =
                            palette_line_moments(backend, &block, w, (cols, rows), want_cols);
                        let mut exp_r = [(0i128, 0i128); 64];
                        let mut exp_c = [(0i128, 0i128); 64];
                        for r in 0..rows {
                            for c in 0..cols {
                                let s = i128::from(block[r * w + c]);
                                exp_r[r].0 += s;
                                exp_r[r].1 += s * s;
                                if want_cols {
                                    exp_c[c].0 += s;
                                    exp_c[c].1 += s * s;
                                }
                            }
                        }
                        assert_eq!(got_r, exp_r, "rows cols={cols} rows={rows} bits={bits}");
                        assert_eq!(got_c, exp_c, "cols cols={cols} rows={rows} bits={bits}");
                    }
                    for size in 2..=8usize {
                        let colors: Vec<u16> = (0..size)
                            .map(|k| ((k * usize::from(peak)) / (size - 1)) as u16)
                            .collect();
                        let work: Vec<u8> = (0..w * h)
                            .map(|i| ((i * 7 + i / w * 3) % size) as u8)
                            .collect();
                        let mut exp_sse = 0u64;
                        let mut row_sse_sum = 0u64;
                        super::super::encode_simd!(Some(backend), simd => {
                            let (lo, hi) = palette_lut(simd, &colors);
                            for r in 0..rows {
                                let base = r * w;
                                let mut row_exp = 0u64;
                                for c in 0..cols {
                                    let s = block[base + c];
                                    let rec = colors[usize::from(work[base + c])];
                                    row_exp += u64::from(s.abs_diff(rec)).pow(2);
                                }
                                let row_got = palette_indexed_sse_row(
                                    simd,
                                    &block[base..base + cols],
                                    &work[base..base + cols],
                                    lo,
                                    hi,
                                );
                                assert_eq!(row_got, row_exp, "row r={r} cols={cols} size={size}");
                                exp_sse += row_exp;
                                row_sse_sum += row_got;
                            }
                        });
                        let got_sse =
                            palette_indexed_sse(backend, &block, &work, w, (cols, rows), &colors);
                        assert_eq!(
                            got_sse, exp_sse,
                            "block cols={cols} rows={rows} size={size}"
                        );
                        assert_eq!(got_sse, row_sse_sum);
                    }
                }
            }
        }
    }
}
