// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion search on 8-bit analysis planes and 8/10-bit closed-loop luma.
//! The maximum 8x8 SAD is 64 × 1023 = 65_472. Larger HME blocks sum in u32.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt, SimdIntWiden as _, SimdMask as _,
    SimdNarrow as _, SimdSplit, SimdWiden as _, u8x16, u8x32, u16x8, u16x16, u32x4, u64x2,
};

use splot_recon::ReconSample;

use super::{load_last_u8x32, store_last};

/// The positions one SAD call scores, one sample apart horizontally.
pub(crate) const WAYS: usize = 4;

/// A block's best vector and its SAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Motion {
    /// SAD of the block at `mv`.
    pub(crate) sad: u32,
    /// Full-sample vector `[x, y]` at the plane's resolution.
    pub(crate) mv: [i16; 2],
}

impl Motion {
    /// No vector yet: every SAD beats it.
    pub(crate) const NONE: Self = Self {
        sad: u32::MAX,
        mv: [0, 0],
    };
}

/// Whether the 8x8 blocks of a `cols` x `rows` grid fit `src` and, with
/// [`WAYS`] - 1 more columns, `refs`.
fn grid_fits(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    cols: usize,
    rows: usize,
) -> bool {
    let width = cols * 8;
    let needed = |stride: usize, extra: usize| (rows * 8 - 1) * stride + width + extra;
    cols > 0
        && rows > 0
        && src_stride >= width
        && ref_stride >= width + WAYS - 1
        && src.len() >= needed(src_stride, 0)
        && refs.len() >= needed(ref_stride, WAYS - 1)
}

/// `out[b][lane]`: the SAD of 8x8 block `b` of a `cols`-wide grid of `src`
/// against `refs` moved right by `lane` samples. A grid that does not fit
/// its planes scores `u32::MAX` everywhere.
#[cfg(test)]
pub(super) fn sad8x8_x4_scalar(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    cols: usize,
    out: &mut [[u32; WAYS]],
) {
    let rows = out.len() / cols.max(1);
    if !grid_fits((src, src_stride), (refs, ref_stride), cols, rows) {
        out.fill([u32::MAX; WAYS]);
        return;
    }
    for (index, sads) in out.iter_mut().enumerate().take(cols * rows) {
        let (x, y) = (index % cols * 8, index / cols * 8);
        *sads = core::array::from_fn(|lane| {
            (0..64)
                .map(|i| {
                    let (dy, dx) = (y + i / 8, x + i % 8);
                    u32::from(src[dy * src_stride + dx].abs_diff(refs[dy * ref_stride + dx + lane]))
                })
                .sum()
        });
    }
}

/// [`sad8x8_x4_scalar`] with each source row loaded once for the four
/// positions, two horizontally adjacent blocks per 16-lane row.
pub(super) fn sad8x8_x4_simd(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    cols: usize,
    out: &mut [[u32; WAYS]],
) {
    let rows = out.len() / cols.max(1);
    if !grid_fits((src, src_stride), (refs, ref_stride), cols, rows) {
        out.fill([u32::MAX; WAYS]);
        return;
    }
    if splot_recon::encode_v4::motion::sad8x8_x4_v4(
        crate::simd_backend(),
        src,
        src_stride,
        refs,
        ref_stride,
        cols,
        out,
    ) {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = crate::simd_backend().and_then(splot_core::simd::SimdBackend::avx2_token) {
        use core::arch::x86_64::*;
        fearless_simd::kernel!(
            /// Each 128-bit half scores a separate offset. The two qwords within it score adjacent blocks.
            #[inline]
            fn grid(
                t: Avx2,
                source: (&[u8], usize),
                reference: (&[u8], usize),
                cols: usize,
                out: &mut [[u32; WAYS]],
            ) {
                let (src, ss) = source;
                let (refs, rs) = reference;
                for (y, scores) in out.chunks_exact_mut(cols).enumerate() {
                    for (x, pair) in scores.chunks_mut(2).enumerate() {
                        let read = |row: &[u8]| {
                            if pair.len() == 2 {
                                __m128i::from(u8x16::from_slice(t, &row[..16]))
                            } else {
                                _mm_cvtsi64_si128(i64::from_le_bytes(
                                    *row.first_chunk().unwrap_or(&[0; 8]),
                                ))
                            }
                        };
                        let mut sums = [_mm256_setzero_si256(); WAYS / 2];
                        for row in y * 8..y * 8 + 8 {
                            let s = _mm256_broadcastsi128_si256(read(&src[row * ss + x * 16..]));
                            let window = &refs[row * rs + x * 16..];
                            for (i, sum) in sums.iter_mut().enumerate() {
                                let candidates = _mm256_set_m128i(
                                    read(&window[i * 2 + 1..]),
                                    read(&window[i * 2..]),
                                );
                                *sum = _mm256_add_epi64(*sum, _mm256_sad_epu8(s, candidates));
                            }
                        }
                        for (i, sum) in sums.into_iter().enumerate() {
                            let lo = _mm256_castsi256_si128(sum);
                            let hi = _mm256_extracti128_si256::<1>(sum);
                            pair[0][i * 2] = _mm_cvtsi128_si32(lo) as u32;
                            pair[0][i * 2 + 1] = _mm_cvtsi128_si32(hi) as u32;
                            if let Some(right) = pair.get_mut(1) {
                                right[i * 2] = _mm_extract_epi32::<2>(lo) as u32;
                                right[i * 2 + 1] = _mm_extract_epi32::<2>(hi) as u32;
                            }
                        }
                    }
                }
            }
        );
        return grid(t, (src, src_stride), (refs, ref_stride), cols, out);
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = crate::simd_backend().and_then(splot_core::simd::SimdBackend::neon_token) {
        use core::arch::aarch64::*;
        fearless_simd::kernel!(
            fn neon_grid(
                t: Neon,
                src_plane: (&[u8], usize),
                refs_plane: (&[u8], usize),
                cols: usize,
                out: &mut [[u32; WAYS]],
            ) {
                let (src, src_stride) = src_plane;
                let (refs, ref_stride) = refs_plane;
                let rows = out.len() / cols;
                for (block_y, row_out) in out.chunks_exact_mut(cols).enumerate().take(rows) {
                    for (pair_idx, pair) in row_out.chunks_mut(2).enumerate() {
                        let col = pair_idx * 2;
                        let s_base = block_y * 8 * src_stride + col * 8;
                        let r_base = block_y * 8 * ref_stride + col * 8;
                        if pair.len() == 2 {
                            let mut acc0 = vdupq_n_u16(0);
                            let mut acc1 = vdupq_n_u16(0);
                            let mut acc2 = vdupq_n_u16(0);
                            let mut acc3 = vdupq_n_u16(0);
                            for dy in 0..8 {
                                let s_row = &src[s_base + dy * src_stride..];
                                let r_row = &refs[r_base + dy * ref_stride..];
                                let s: uint8x16_t = u8x16::from_slice(t, &s_row[..16]).into();
                                let r0: uint8x16_t = u8x16::from_slice(t, &r_row[..16]).into();
                                let r3: uint8x16_t = u8x16::from_slice(t, &r_row[3..19]).into();
                                let tail = vextq_u8::<13>(r3, r3);
                                let r1 = vextq_u8::<1>(r0, tail);
                                let r2 = vextq_u8::<2>(r0, tail);
                                acc0 = vpadalq_u8(acc0, vabdq_u8(s, r0));
                                acc1 = vpadalq_u8(acc1, vabdq_u8(s, r1));
                                acc2 = vpadalq_u8(acc2, vabdq_u8(s, r2));
                                acc3 = vpadalq_u8(acc3, vabdq_u8(s, r3));
                            }
                            let s0 = vpaddlq_u16(acc0);
                            let s1 = vpaddlq_u16(acc1);
                            let s2 = vpaddlq_u16(acc2);
                            let s3 = vpaddlq_u16(acc3);
                            let left01 = vpadd_u32(vget_low_u32(s0), vget_low_u32(s1));
                            let left23 = vpadd_u32(vget_low_u32(s2), vget_low_u32(s3));
                            pair[0] = [
                                vget_lane_u32::<0>(left01),
                                vget_lane_u32::<1>(left01),
                                vget_lane_u32::<0>(left23),
                                vget_lane_u32::<1>(left23),
                            ];
                            let right01 = vpadd_u32(vget_high_u32(s0), vget_high_u32(s1));
                            let right23 = vpadd_u32(vget_high_u32(s2), vget_high_u32(s3));
                            pair[1] = [
                                vget_lane_u32::<0>(right01),
                                vget_lane_u32::<1>(right01),
                                vget_lane_u32::<0>(right23),
                                vget_lane_u32::<1>(right23),
                            ];
                        } else {
                            let mut acc02 = vdupq_n_u16(0);
                            let mut acc13 = vdupq_n_u16(0);
                            for dy in 0..8 {
                                let s_row = &src[s_base + dy * src_stride..];
                                let r_row = &refs[r_base + dy * ref_stride..];
                                let s_u64 = u64::from_le_bytes(
                                    *s_row.first_chunk::<8>().unwrap_or(&[0; 8]),
                                );
                                let r0_u64 = u64::from_le_bytes(
                                    *r_row.first_chunk::<8>().unwrap_or(&[0; 8]),
                                );
                                let r3_u64 = u64::from_le_bytes(
                                    *r_row[3..11].first_chunk::<8>().unwrap_or(&[0; 8]),
                                );
                                let r016: uint8x16_t = u64x2::load_array(t, [r0_u64, r3_u64 >> 40])
                                    .bitcast::<u8x16<_>>()
                                    .into();
                                let s8 = vcreate_u8(s_u64);
                                let s16 = vcombine_u8(s8, s8);
                                let r02 = vcombine_u8(
                                    vget_low_u8(r016),
                                    vget_low_u8(vextq_u8::<2>(r016, r016)),
                                );
                                let r13 = vcombine_u8(
                                    vget_low_u8(vextq_u8::<1>(r016, r016)),
                                    vcreate_u8(r3_u64),
                                );
                                acc02 = vpadalq_u8(acc02, vabdq_u8(s16, r02));
                                acc13 = vpadalq_u8(acc13, vabdq_u8(s16, r13));
                            }
                            let s02 = vpaddlq_u16(acc02);
                            let s13 = vpaddlq_u16(acc13);
                            let p02 = vpadd_u32(vget_low_u32(s02), vget_high_u32(s02));
                            let p13 = vpadd_u32(vget_low_u32(s13), vget_high_u32(s13));
                            pair[0] = [
                                vget_lane_u32::<0>(p02),
                                vget_lane_u32::<0>(p13),
                                vget_lane_u32::<1>(p02),
                                vget_lane_u32::<1>(p13),
                            ];
                        }
                    }
                }
            }
        );
        return neon_grid(t, (src, src_stride), (refs, ref_stride), cols, out);
    }
    super::encode_simd!(simd => {
        let wide = |row: &[u8]| {
            let (lo, hi) = u8x16::from_slice(simd, &row[..16]).widen();
            lo.combine(hi)
        };
        let source = (src, src_stride);
        let reference = (refs, ref_stride);
        let offsets = [0, 1, 2, 3];
        for block_row in 0..rows {
            let y = block_row * 8;
            let mut col = 0;
            while col + 2 <= cols {
                let acc = row_sads(simd, wide, source, reference, (col * 8, y), offsets);
                let index = block_row * cols + col;
                let halves = acc.map(u16x16::split);
                out[index] = halves.map(|(lo, _)| u32::from(lo.reduce_sum()));
                out[index + 1] = halves.map(|(_, hi)| u32::from(hi.reduce_sum()));
                col += 2;
            }
            if col < cols {
                let strip = (col * 8, y);
                let acc = row_sads(simd, |r| load8(simd, r), source, reference, strip, offsets);
                out[block_row * cols + col] = acc.map(|acc| u32::from(acc.reduce_sum()));
            }
        }
    });
}

#[inline]
pub(super) fn load8<S: Simd, T: ReconSample>(simd: S, row: &[T]) -> u16x8<S> {
    if let Some(words) = T::u16_slice(row) {
        return u16x8::from_slice(simd, &words[..8]);
    }
    let bytes = T::u8_slice(row)
        .and_then(|r| r.first_chunk())
        .copied()
        .unwrap_or_default();
    u64x2::load_array(simd, [u64::from_le_bytes(bytes), 0])
        .bitcast::<u8x16<_>>()
        .widen()
        .0
}

/// SADs for complete 8×8 motion blocks at horizontal sample offsets.
#[inline]
pub(crate) fn sad8x8<T: ReconSample, const N: usize>(
    source: (&[T], usize),
    reference: (&[T], usize),
    offsets: [usize; N],
) -> [u32; N] {
    super::encode_simd!(simd => {
        row_sads(simd, |r| load8(simd, r), source, reference, (0, 0), offsets)
            .map(|acc| u32::from(acc.reduce_sum()))
    })
}

#[inline]
fn row_sads<S: Simd, T, V: SimdInt<S, Element = u16, Unsigned = V>, const N: usize>(
    simd: S,
    load: impl Fn(&[T]) -> V,
    (src, src_stride): (&[T], usize),
    (refs, ref_stride): (&[T], usize),
    (x, y): (usize, usize),
    offsets: [usize; N],
) -> [V; N] {
    let mut acc = [V::splat(simd, 0); N];
    for row in y..y + 8 {
        let source = load(&src[row * src_stride + x..]);
        let candidates = &refs[row * ref_stride + x..];
        for (offset, acc) in offsets.into_iter().zip(&mut acc) {
            let candidate = load(&candidates[offset..]);
            *acc += (source - candidate).cast_signed().unsigned_abs();
        }
    }
    acc
}

/// `out[i]`: the wrapping sum of each 2x2 group of a `cols`-wide grid of
/// `input`, for the `(cols / 2) x (rows / 2)` groups that `out` holds.
#[cfg(test)]
pub(super) fn sad_quads_scalar(input: &[[u32; WAYS]], cols: usize, out: &mut [[u32; WAYS]]) {
    let (half_cols, half_rows) = (cols / 2, input.len() / cols.max(1) / 2);
    for (index, sum) in out.iter_mut().enumerate().take(half_cols * half_rows) {
        let at = index / half_cols * 2 * cols + index % half_cols * 2;
        *sum = core::array::from_fn(|lane| {
            [at, at + 1, at + cols, at + cols + 1]
                .iter()
                .fold(0u32, |sum, &i| sum.wrapping_add(input[i][lane]))
        });
    }
}

/// [`sad_quads_scalar`] in [`WAYS`] `u32` lanes.
pub(super) fn sad_quads_simd(input: &[[u32; WAYS]], cols: usize, out: &mut [[u32; WAYS]]) {
    let (half_cols, half_rows) = (cols / 2, input.len() / cols.max(1) / 2);
    super::encode_simd!(simd => {
        let load = |i: usize| u32x4::load_array_ref(simd, &input[i]);
        for (index, sum) in out.iter_mut().enumerate().take(half_cols * half_rows) {
            let at = index / half_cols * 2 * cols + index % half_cols * 2;
            *sum = *(load(at) + load(at + 1) + load(at + cols) + load(at + cols + 1));
        }
    });
}

/// Moves each `best` to the first lane of its `sads` that scores below it;
/// lane `l` is the vector `mv + [l, 0]`.
#[cfg(test)]
pub(super) fn keep_best_scalar(sads: &[[u32; WAYS]], mv: [i16; 2], best: &mut [Motion]) {
    for (sads, best) in sads.iter().zip(best) {
        for (lane, &sad) in sads.iter().enumerate() {
            if sad < best.sad {
                *best = Motion {
                    sad,
                    mv: [mv[0].wrapping_add(lane as i16), mv[1]],
                };
            }
        }
    }
}

/// [`keep_best_scalar`] with a lane minimum per block.
pub(super) fn keep_best_simd(sads: &[[u32; WAYS]], mv: [i16; 2], best: &mut [Motion]) {
    super::encode_simd!(simd => {
        for (sads, best) in sads.iter().zip(best.iter_mut()) {
            let sads = u32x4::load_array_ref(simd, sads);
            let select = || {
                #[cfg(target_arch="x86_64")]
                if let Some(t) = simd.level().as_avx2() {
                    use core::arch::x86_64::*;
                    fearless_simd::kernel!(
                        /// Keep the minimum broadcast so a single equality mask preserves the first lane on ties.
                        #[inline]
                        fn best_lane(_t: Avx2, s: __m128i) -> (u32, i16) {
                            let m = _mm_min_epu32(s, _mm_shuffle_epi32::<0x4e>(s));
                            let low = _mm_min_epu32(m, _mm_shuffle_epi32::<0xb1>(m));
                            let lanes = _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(s, low)));
                            (_mm_cvtsi128_si32(low) as u32, lanes.trailing_zeros() as i16)
                        }
                    );
                    return best_lane(t, sads.into());
                }
                let min = sads.reduce_min();
                (min, sads.simd_eq(min).to_bitmask().trailing_zeros() as i16)
            };
            let (min, lane) = select();
            if min < best.sad {
                *best = Motion {
                    sad: min,
                    mv: [mv[0].wrapping_add(lane), mv[1]],
                };
            }
        }
    });
}

/// Rounded 2×2 means for the columns all three slices hold.
#[cfg(test)]
pub(super) fn downscale_row_scalar(top: &[u8], bottom: &[u8], out: &mut [u8]) {
    let rows = top.chunks_exact(2).zip(bottom.chunks_exact(2));
    for ((a, b), dst) in rows.zip(out) {
        let sum: u16 = a.iter().chain(b).copied().map(u16::from).sum();
        *dst = ((sum + 2) / 4) as u8;
    }
}

/// [`downscale_row_scalar`] in 16 lanes; a final group overlaps the one
/// before it.
pub(super) fn downscale_row_simd(top: &[u8], bottom: &[u8], out: &mut [u8]) {
    let len = out.len().min(top.len() / 2).min(bottom.len() / 2);
    let (top, bottom, out) = (&top[..2 * len], &bottom[..2 * len], &mut out[..len]);
    super::encode_simd!(simd => {
        let rows = top.chunks_exact(32).zip(bottom.chunks_exact(32));
        for ((a, b), dst) in rows.zip(out.chunks_exact_mut(16)) {
            box_mean_u8(u8x32::from_slice(simd, a), u8x32::from_slice(simd, b)).store_slice(dst);
        }
        if !len.is_multiple_of(16) {
            let lanes = box_mean_u8(load_last_u8x32(simd, top), load_last_u8x32(simd, bottom));
            store_last(out, &lanes.into());
        }
    });
}

#[inline]
fn box_mean<S: Simd, V: SimdSplit<S>, A: SimdInt<S, Element = u16>>(
    top: V,
    bottom: V,
    add: impl Fn(V::Split, V::Split) -> A,
) -> A {
    let pairs = |row: V| {
        let (lo, hi) = row.split();
        let (even, odd) = lo.deinterleave(hi);
        add(even, odd)
    };
    (pairs(top) + pairs(bottom) + 2) >> 2
}

#[inline]
fn box_mean_u8<S: Simd>(top: u8x32<S>, bottom: u8x32<S>) -> u8x16<S> {
    let (lo, hi) = box_mean(top, bottom, |even, odd| {
        let (lo, hi) = even.widening_add(odd);
        lo.combine(hi)
    })
    .split();
    lo.narrow(hi)
}

/// Loads the samples of `row` from `x`; its last sample fills the lanes past the end.
#[inline]
fn load_extended<T: Copy, V>(row: &[T], x: usize, load: impl Fn(&[T; 16]) -> V) -> V {
    let src = &row[x.min(row.len())..];
    if let Some(group) = src.first_chunk() {
        load(group)
    } else {
        let mut buf = [row[row.len() - 1]; 16];
        buf[..src.len()].copy_from_slice(src);
        load(&buf)
    }
}

#[inline]
fn luma16<S: Simd, T: ReconSample>(simd: S, row: &[T], x: usize, shift: u32) -> u8x16<S> {
    if shift == 0
        && let Some(bytes) = T::u8_slice(row)
    {
        return load_extended(bytes, x, |group| u8x16::load_array_ref(simd, group));
    }
    let (lo, hi) = (load_extended(row, x, |group| T::lanes(simd, group)) >> shift).split();
    lo.narrow(hi)
}

/// `row >> shift`, which must fit 8 bits, extended by its last sample.
pub(crate) fn luma_row<T: ReconSample>(row: &[T], shift: u32, out: &mut [u8]) {
    debug_assert!(out.len().is_multiple_of(16));
    super::encode_simd!(simd => {
        for (i, dst) in out.chunks_exact_mut(16).enumerate() {
            luma16(simd, row, 16 * i, shift).store_slice(dst);
        }
    });
}

/// Rounded 2×2 means of the [`luma_row`] of `top` and of `bottom`.
pub(crate) fn half_luma_row<T: ReconSample>(top: &[T], bottom: &[T], shift: u32, out: &mut [u8]) {
    debug_assert!(out.len().is_multiple_of(16));
    super::encode_simd!(simd => {
        let load = |row: &[T], x| {
            luma16(simd, row, x, shift).combine(luma16(simd, row, x + 16, shift))
        };
        for (i, dst) in out.chunks_exact_mut(16).enumerate() {
            box_mean_u8(load(top, 32 * i), load(bottom, 32 * i)).store_slice(dst);
        }
    });
}

/// Rounded 2×2 means for closed-loop motion search. Each input sample is at
/// most 1023. Repeat the last column when the width is odd.
pub(crate) fn rounded_half_row(top: &[u16], bottom: &[u16], out: &mut [u16]) {
    super::encode_simd!(simd => {
        for ((a, b), dst) in top.chunks(16).zip(bottom.chunks(16)).zip(out.chunks_mut(8)) {
            let load = |row| load_extended(row, 0, |group| u16x16::load_array_ref(simd, group));
            let means = box_mean(load(a), load(b), |x, y| x + y);
            if dst.len() == 8 {
                means.store_slice(dst);
            } else {
                dst.copy_from_slice(&means.as_slice()[..dst.len()]);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    /// Every row length around the vectors, both depths, an 8-bit row as
    /// `u8` and as `u16`, and an output past the last sample.
    #[test]
    fn luma_rows_match_scalar() {
        for (bits, shift) in [(8, 0), (10, 2)] {
            for len in 1..=100 {
                let [top, bottom] = [5, 6].map(|seed| test_samples(len, bits, seed));
                let at = |row: &[u16], x: usize| row[x.min(len - 1)] >> shift;
                let full: Vec<u8> = (0..112).map(|x| at(&top, x) as u8).collect();
                let half: Vec<u8> = (0..64)
                    .map(|x| {
                        let pair = |row| at(row, 2 * x) + at(row, 2 * x + 1);
                        ((pair(&top) + pair(&bottom) + 2) >> 2) as u8
                    })
                    .collect();
                let mut out = [0; 112];
                luma_row(&top, shift, &mut out);
                assert_eq!(out[..], full, "{bits}-bit, {len}");
                half_luma_row(&top, &bottom, shift, &mut out[..64]);
                assert_eq!(out[..64], half, "{bits}-bit, {len}");
                if bits == 8 {
                    let (top, bottom) = (bytes(&top), bytes(&bottom));
                    luma_row(&top, shift, &mut out);
                    assert_eq!(out[..], full, "bytes, {len}");
                    half_luma_row(&top, &bottom, shift, &mut out[..64]);
                    assert_eq!(out[..64], half, "bytes, {len}");
                }
            }
        }
    }

    proptest! {
        /// Different source and reference samples and strides, grids up to
        /// 5x3 (covering 4-block V4 lanes), and a source or reference slice one
        /// sample short of the grid.
        #[test]
        fn sads_match_scalar(
            (cols, rows, src_stride, ref_stride) in (1usize..6, 1usize..4, 0usize..5, 0usize..9),
            seed in prop::collection::vec(any::<u8>(), 4096),
            short in 0u8..3,
        ) {
            let src_stride = cols * 8 + src_stride;
            let ref_stride = cols * 8 + WAYS - 1 + ref_stride;
            let mut src: Vec<u8> = seed.iter().take(rows * 8 * src_stride).copied().collect();
            let mut refs: Vec<u8> =
                seed.iter().rev().map(|s| s.wrapping_mul(7) ^ 0x5a).take(rows * 8 * ref_stride).collect();
            match short {
                1 => src.truncate((rows * 8 - 1) * src_stride + cols * 8 - 1),
                2 => refs.truncate((rows * 8 - 1) * ref_stride + cols * 8 + WAYS - 2),
                _ => {}
            }
            let (mut scalar, mut simd) = (vec![[1; WAYS]; cols * rows], vec![[2; WAYS]; cols * rows]);
            sad8x8_x4_scalar((&src, src_stride), (&refs, ref_stride), cols, &mut scalar);
            sad8x8_x4_simd((&src, src_stride), (&refs, ref_stride), cols, &mut simd);
            if short == 0 {
                let single = sad8x8((&src, src_stride), (&refs, ref_stride), [0]);
                prop_assert_eq!(single, [scalar[0][0]]);
                let high = |v: &[u8]| v.iter().map(|&x| u16::from(x) * 4).collect::<Vec<_>>();
                let (s, r) = (high(&src), high(&refs));
                let (a, b) = ((s.as_slice(), src_stride), (r.as_slice(), ref_stride));
                let [left, centre, right, _] = scalar[0].map(|sad| sad * 4);
                prop_assert_eq!(sad8x8(a, b, [0, 2]), [left, right]);
                prop_assert_eq!(sad8x8(a, b, [0, 1, 2]), [left, centre, right]);
            }
            prop_assert_eq!(&scalar, &simd);
            prop_assert_eq!(short > 0, scalar.iter().all(|sads| *sads == [u32::MAX; WAYS]));
        }

        /// Odd grid sides, short outputs, and sums that wrap.
        #[test]
        fn quads_and_best_match_scalar(
            cols in 1usize..7,
            values in prop::collection::vec(
                prop_oneof![3 => 0u32..20_000, 1 => any::<u32>()].prop_map(|v| [v, v / 3, v ^ 0x55, v.rotate_left(3)]),
                0..49,
            ),
            prior in prop::collection::vec(prop_oneof![Just(u32::MAX), 0u32..30_000], 0..30),
            mv in any::<[i16; 2]>(),
        ) {
            let mut scalar = vec![[7; WAYS]; values.len() / 3];
            let mut simd = scalar.clone();
            sad_quads_scalar(&values, cols, &mut scalar);
            sad_quads_simd(&values, cols, &mut simd);
            prop_assert_eq!(scalar, simd);
            let mut scalar: Vec<Motion> = prior.iter().map(|&sad| Motion { sad, mv: [3, -4] }).collect();
            let mut simd = scalar.clone();
            keep_best_scalar(&values, mv, &mut scalar);
            keep_best_simd(&values, mv, &mut simd);
            prop_assert_eq!(scalar, simd);
        }

        #[test]
        fn rounded_half_matches_scalar(
            rows in prop::collection::vec(
                prop_oneof![Just((0, 0)), Just((1023, 1023)), (0u16..=1023, 0u16..=1023)], 1..66,
            ),
        ) {
            let (top, bottom): (Vec<_>, Vec<_>) = rows.iter().copied().unzip();
            let mut out = vec![0; rows.len().div_ceil(2)];
            rounded_half_row(&top, &bottom, &mut out);
            for (value, columns) in out.iter().zip(rows.chunks(2)) {
                let (a, b) = columns[0];
                let (c, d) = columns[columns.len() - 1];
                prop_assert_eq!(*value, (a + b + c + d + 2) / 4);
            }
        }

        /// Rows of any length, `top` and `bottom` of different lengths.
        #[test]
        fn downscale_matches_scalar(
            top in prop::collection::vec(any::<u8>(), 0..80),
            bottom in prop::collection::vec(any::<u8>(), 0..80),
            out_len in 0usize..41,
        ) {
            let (mut scalar, mut simd) = (vec![9; out_len], vec![9; out_len]);
            downscale_row_scalar(&top, &bottom, &mut scalar);
            downscale_row_simd(&top, &bottom, &mut simd);
            prop_assert_eq!(scalar, simd);
        }
    }

    #[test]
    fn maximum_motion_sad_fits() {
        let sads = sad8x8((&[0u16; 64], 8), (&[1023; 80], 10), [0, 2]);
        assert_eq!(sads, [64 * 1023; 2]);
    }

    #[test]
    fn lanes_are_horizontal_positions() {
        let stride = 16 + WAYS - 1;
        let refs: Vec<u8> = (0..8 * stride).map(|i| (i * 37 % 251) as u8).collect();
        let src: Vec<u8> = (0..8 * 16)
            .map(|i| refs[i / 16 * stride + i % 16 + 2])
            .collect();
        let mut sads = [[0; WAYS]; 2];
        sad8x8_x4_simd((&src, 16), (&refs, stride), 2, &mut sads);
        assert!(
            sads.iter().all(|s| s[2] == 0 && s[0] > 0 && s[3] > 0),
            "{sads:?}"
        );
        let mut best = [Motion::NONE, Motion { sad: 0, mv: [9, 9] }];
        keep_best_simd(&sads, [-1, 5], &mut best);
        assert_eq!(
            best,
            [Motion { sad: 0, mv: [1, 5] }, Motion { sad: 0, mv: [9, 9] }]
        );
        let mut half = [0; 3];
        downscale_row_simd(&[0, 1, 0, 1, 255, 255], &[0, 0, 1, 0, 255, 254], &mut half);
        assert_eq!(half, [0, 1, 255]);
    }

    #[test]
    fn downscale_matches_scalar_at_every_tail_length() {
        for len in tail_lengths(16).chain([256, 257, 289, 480, 513]) {
            let row = |seed| -> Vec<u8> {
                let mut pixels: Vec<_> = test_samples(2 * len + 1, 8, seed)
                    .into_iter()
                    .map(|x| x as u8)
                    .collect();
                if len >= 256 {
                    pixels[..32].fill(0);
                    pixels[32..64].fill(255);
                    pixels[64..128].copy_from_slice(&[0, 255].repeat(32));
                }
                pixels
            };
            let (top, bottom) = (row(1), row(2));
            let (mut scalar, mut simd) = (vec![9; len + GUARDS], vec![9; len + GUARDS]);
            downscale_row_scalar(&top, &bottom, &mut scalar);
            downscale_row_simd(&top, &bottom, &mut simd);
            assert_eq!(simd, scalar, "{len}");
            assert!(simd[len..].iter().all(|&guard| guard == 9));
        }
    }

    #[test]
    fn rounded_half_matches_scalar_at_lane_boundaries() {
        for len in 1..=49 {
            let random = |seed: u32| test_samples(len, 10, seed + len as u32);
            let alt: Vec<_> = (0..len).map(|i| (i % 2) as u16 * 1023).collect();
            let inverse = alt.iter().map(|&x| 1023 - x).collect();
            let cases = [
                ("zero", vec![0; len], vec![0; len]),
                ("max", vec![1023; len], vec![1023; len]),
                ("alt", alt, inverse),
                ("rand", random(11), random(29)),
            ];
            for (name, top, bottom) in cases {
                let mut out = vec![77; len.div_ceil(2)];
                rounded_half_row(&top, &bottom, &mut out);
                let expected: Vec<u16> = (0..out.len())
                    .map(|x| {
                        let i0 = 2 * x;
                        let i1 = (i0 + 1).min(len - 1);
                        (top[i0] + bottom[i0] + top[i1] + bottom[i1] + 2) / 4
                    })
                    .collect();
                assert_eq!(out, expected, "{name} len={len}");
            }
        }
    }
}
