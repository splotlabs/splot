// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion search kernels. The open-loop search uses 8-bit planes for block
//! SADs and comparisons at four horizontal positions. The closed-loop search
//! halves 8-bit and 10-bit luma planes with rounded 2×2 means.
//!
//! The SIMD forms keep one SAD lane per position. An 8x8 SAD of `u8` samples
//! is at most `64 * 255`, so a `u16` row accumulator cannot overflow; sums
//! of SADs wrap in `u32` on both paths.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt, SimdIntWiden as _, SimdMask as _,
    SimdNarrow as _, SimdSplit as _, SimdWiden as _, u8x16, u16x8, u16x16, u32x4, u64x2,
};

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
        crate::kernel_selection(),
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
        let narrow = |row: &[u8]| {
            u64x2::load_array(
                simd,
                [u64::from_le_bytes(*row.first_chunk::<8>().unwrap_or(&[0; 8])), 0],
            )
            .bitcast::<u8x16<_>>()
            .widen()
            .0
        };
        for block_row in 0..rows {
            let y = block_row * 8;
            let mut col = 0;
            while col + 2 <= cols {
                let acc = row_sads(simd, wide, (src, src_stride), (refs, ref_stride), (col * 8, y));
                let index = block_row * cols + col;
                let halves = acc.map(u16x16::split);
                out[index] = halves.map(|(lo, _)| u32::from(lo.reduce_sum()));
                out[index + 1] = halves.map(|(_, hi)| u32::from(hi.reduce_sum()));
                col += 2;
            }
            if col < cols {
                let strip = (col * 8, y);
                let acc = row_sads(simd, narrow, (src, src_stride), (refs, ref_stride), strip);
                out[block_row * cols + col] = acc.map(|acc| u32::from(acc.reduce_sum()));
            }
        }
    });
}

/// Sum absolute differences by column over eight rows, once per position.
/// Each input is a widened byte, so the signed difference fits in `i16`.
#[inline]
fn row_sads<S: Simd, V: SimdInt<S, Element = u16, Unsigned = V>>(
    simd: S,
    load: impl Fn(&[u8]) -> V,
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    (x, y): (usize, usize),
) -> [V; WAYS] {
    let mut acc = [V::splat(simd, 0); WAYS];
    for row in y..y + 8 {
        let source = load(&src[row * src_stride + x..]);
        let candidates = &refs[row * ref_stride + x..];
        for (lane, acc) in acc.iter_mut().enumerate() {
            let candidate = load(&candidates[lane..]);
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
    let len = out.len().min(top.len() / 2).min(bottom.len() / 2);
    for (i, out) in out.iter_mut().enumerate().take(len) {
        let sum: u16 = [top[2 * i], top[2 * i + 1], bottom[2 * i], bottom[2 * i + 1]]
            .iter()
            .map(|&s| u16::from(s))
            .sum();
        *out = ((sum + 2) / 4) as u8;
    }
}

/// [`downscale_row_scalar`] in 16 lanes; a final group overlaps the one
/// before it.
pub(super) fn downscale_row_simd(top: &[u8], bottom: &[u8], out: &mut [u8]) {
    let len = out.len().min(top.len() / 2).min(bottom.len() / 2);
    let (top, bottom, out) = (&top[..2 * len], &bottom[..2 * len], &mut out[..len]);
    if splot_recon::encode_v4::motion::downscale_row_v4(crate::kernel_selection(), top, bottom, out)
    {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if len >= 16
        && let Some(t) = crate::simd_backend().and_then(splot_core::simd::SimdBackend::avx2_token)
    {
        use core::arch::x86_64::*;
        use fearless_simd::{SimdFrom as _, u8x32};
        fearless_simd::kernel!(
            /// 256-bit `vpmaddubsw` 2x2 downscale producing 16 bytes per iteration.
            #[inline]
            fn downscale_avx2(t: Avx2, top: &[u8], bottom: &[u8], out: &mut [u8]) {
                let len = out.len();
                let ones = _mm256_set1_epi8(1);
                let mut group = |i: usize| {
                    let pairs = |row: &[u8]| {
                        let v = u8x32::from_slice(t, &row[2 * i..2 * i + 32]);
                        _mm256_maddubs_epi16(v.into(), ones)
                    };
                    let sum = _mm256_add_epi16(pairs(top), pairs(bottom));
                    let avg = _mm256_srli_epi16::<2>(_mm256_add_epi16(sum, _mm256_set1_epi16(2)));
                    let packed = _mm256_packus_epi16(avg, avg);
                    let ordered = _mm256_permute4x64_epi64::<0xd8>(packed);
                    u8x16::simd_from(t, _mm256_castsi256_si128(ordered))
                        .store_slice(&mut out[i..i + 16]);
                };
                for i in (0..=len - 16).step_by(16) {
                    group(i);
                }
                if !len.is_multiple_of(16) {
                    group(len - 16);
                }
            }
        );
        return downscale_avx2(t, top, bottom, out);
    }
    super::encode_simd!(simd => {
        let means = |(top_lo, top_hi), (bot_lo, bot_hi)| {
            box_mean(top_lo, bot_lo).narrow(box_mean(top_hi, bot_hi))
        };
        let mut i = 0;
        while i + 16 <= len {
            let load = |row: &[u8]| {
                (
                    u8x16::from_slice(simd, &row[2 * i..2 * i + 16]),
                    u8x16::from_slice(simd, &row[2 * i + 16..2 * i + 32]),
                )
            };
            means(load(top), load(bottom)).store_slice(&mut out[i..i + 16]);
            i += 16;
        }
        if !len.is_multiple_of(16) {
            let lanes = means(load_last_u8x32(simd, top), load_last_u8x32(simd, bottom));
            store_last(out, &lanes.into());
        }
    });
}

#[inline]
fn box_mean<S: Simd>(a: u8x16<S>, b: u8x16<S>) -> u16x8<S> {
    (a.pairwise_widening_add() + b.pairwise_widening_add() + 2) >> 2
}

#[inline]
fn load_extended<S: Simd>(simd: S, row: &[u16], x: usize) -> u16x16<S> {
    let src = &row[x.min(row.len())..];
    if src.len() >= 16 {
        u16x16::from_slice(simd, &src[..16])
    } else {
        let mut buf = [row[row.len() - 1]; 16];
        buf[..src.len()].copy_from_slice(src);
        u16x16::load_array_ref(simd, &buf)
    }
}

#[inline]
fn luma16<S: Simd>(simd: S, row: &[u16], x: usize, shift: u32) -> u8x16<S> {
    let (lo, hi) = (load_extended(simd, row, x) >> shift).split();
    lo.narrow(hi)
}

pub(crate) fn luma_row(row: &[u16], shift: u32, out: &mut [u8]) {
    debug_assert!(out.len().is_multiple_of(16));
    super::encode_simd!(simd => {
        for (i, dst) in out.chunks_exact_mut(16).enumerate() {
            luma16(simd, row, 16 * i, shift).store_slice(dst);
        }
    });
}

pub(crate) fn half_luma_row(top: &[u16], bottom: &[u16], shift: u32, out: &mut [u8]) {
    debug_assert!(out.len().is_multiple_of(16));
    super::encode_simd!(simd => {
        let mean = |x| box_mean(luma16(simd, top, x, shift), luma16(simd, bottom, x, shift));
        for (i, dst) in out.chunks_exact_mut(16).enumerate() {
            mean(32 * i).narrow(mean(32 * i + 16)).store_slice(dst);
        }
    });
}

/// Rounded 2×2 means for closed-loop motion search. Each input sample is at
/// most 1023. Repeat the last column when the width is odd.
pub(crate) fn rounded_half_row(top: &[u16], bottom: &[u16], out: &mut [u16]) {
    super::encode_simd!(simd => {
        for ((a, b), dst) in top.chunks(16).zip(bottom.chunks(16)).zip(out.chunks_mut(8)) {
            let pairs = |row: &[u16]| {
                let (lo, hi) = load_extended(simd, row, 0).split();
                let (even, odd) = lo.deinterleave(hi);
                even + odd
            };
            let means = (pairs(a) + pairs(b) + 2) >> 2;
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
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    fn samples(len: usize) -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(any::<u8>(), len)
    }

    proptest! {
        /// Different source and reference samples and strides, grids up to
        /// 5x3 (covering 4-block V4 lanes), and a source or reference slice one
        /// sample short of the grid.
        #[test]
        fn sads_match_scalar(
            (cols, rows, src_stride, ref_stride) in (1usize..6, 1usize..4, 0usize..5, 0usize..9),
            seed in samples(4096),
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
        for len in tail_lengths(16).into_iter().chain([256, 257, 289]) {
            let row = |seed| -> Vec<u8> {
                test_samples(2 * len + 1, 8, seed)
                    .iter()
                    .map(|&x| x as u8)
                    .collect()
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
            let cases: [(&str, Vec<u16>, Vec<u16>); 4] = [
                ("zero", vec![0; len], vec![0; len]),
                ("max", vec![1023; len], vec![1023; len]),
                (
                    "alt",
                    (0..len)
                        .map(|i| if i % 2 == 0 { 0 } else { 1023 })
                        .collect(),
                    (0..len)
                        .map(|i| if i % 2 == 0 { 1023 } else { 0 })
                        .collect(),
                ),
                (
                    "rand",
                    test_samples(len, 10, 11 + len as u32),
                    test_samples(len, 10, 29 + len as u32),
                ),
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
