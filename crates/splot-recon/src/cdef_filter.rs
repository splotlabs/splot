// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.18 CDEF (Constrained Directional Enhancement Filter) SIMD primitives.

#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto};
use fearless_simd::{
    Bytes, Select as _, Simd as SimdToken, SimdBase, SimdInt as _, SimdMask as _, i8x16, i16x8,
    i16x16, i32x4, u8x16, u16x8, u16x16, u64x2,
};

use crate::ReconSample;
use splot_core::headers::frame::floor_log2_u32;
use splot_core::simd::SimdBackend;

const DIV_TABLE: [i32; 9] = [0, 840, 420, 280, 210, 168, 140, 120, 105];

fn cdef_primary_taps(strength: i32, coeff_shift: u32) -> [i32; 2] {
    let parity = (strength >> coeff_shift) & 1;
    [4 - parity, 2 + parity]
}

/// AV2 § 7.18.3 `Cdef_Directions8`2`: `(dy, dx)` neighbour offsets.
#[rustfmt::skip]
pub const CDEF_DIRECTIONS: [[[i32; 2]; 2]; 8] = [
    [[-1, 1], [-2, 2]], [[0, 1], [-1, 2]], [[0, 1], [0, 2]], [[0, 1], [1, 2]],
    [[1, 1], [2, 2]], [[1, 0], [2, 1]], [[1, 0], [2, 0]], [[1, 0], [2, -1]],
];

/// AV2 § 7.18.1 `Cdef_Uv_Dir2`8`: chroma direction remap.
pub const CDEF_UV_DIR: [[[usize; 8]; 2]; 2] = [
    [[0, 1, 2, 3, 4, 5, 6, 7], [1, 2, 2, 2, 3, 4, 6, 0]],
    [[7, 0, 2, 4, 5, 6, 6, 6], [0, 1, 2, 3, 4, 5, 6, 7]],
];

macro_rules! with_direction_kernel {
    ($backend:ident, $all:literal, $call:ident) => {{
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = $backend.avx2_token() {
            let result = splot_core::in_scope!(
                avx2,
                $call!(avx2, cdef_direction_avx2, "native", NativeSimd, "avx2")
            );
            if !$all {
                return result;
            }
        }
        splot_core::with_simd!($backend, simd => $call!(
            simd, cdef_direction_rows, "generic", GenericSimd, $backend.kind().as_str()
        ))
    }};
}

#[inline]
pub(crate) fn cdef_direction_with_stride<const STRIDE: usize, const AREA: usize>(
    backend: SimdBackend,
    pad: &[u16; AREA],
    coeff_shift: u32,
) -> (usize, i32) {
    macro_rules! run {
        ($token:ident, $kernel:ident, $name:literal, $kind:ident, $isa:expr) => {
            $kernel(
                $token,
                cdef_direction_input::<_, STRIDE, _>($token, pad, coeff_shift),
            )
        };
    }
    with_direction_kernel!(backend, false, run)
}

/// AV2 § 7.18.2 CDEF direction search over the interior padded block layout using the caller's startup-selected SIMD backend `backend`.
#[inline]
pub fn cdef_direction_padded_with(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
    coeff_shift: u32,
) -> (usize, i32) {
    cdef_direction_with_stride::<CDEF_PADDED_SIDE, CDEF_PADDED_AREA>(backend, pad, coeff_shift)
}

#[expect(clippy::inline_always, reason = "measured CDEF direction hot path")]
#[inline(always)]
fn cdef_direction_input<S: SimdToken, const STRIDE: usize, const AREA: usize>(
    simd: S,
    pad: &[u16; AREA],
    coeff_shift: u32,
) -> [i16x8<S>; 8] {
    let row = |i: usize| {
        let start = (i + 2) * STRIDE + 2;
        u16x8::from_slice(simd, &pad[start..start + 8])
    };
    // 8-bit rows skip the shift: a register-count shift is two micro-ops.
    if coeff_shift == 0 {
        eight_rows(|i| row(i).bitcast::<i16x8<S>>() - 128)
    } else {
        eight_rows(|i| (row(i) >> coeff_shift).bitcast::<i16x8<S>>() - 128)
    }
}

#[expect(clippy::inline_always, reason = "measured CDEF direction hot path")]
#[inline(always)]
fn eight_rows<T>(row: impl Fn(usize) -> T) -> [T; 8] {
    [
        row(0),
        row(1),
        row(2),
        row(3),
        row(4),
        row(5),
        row(6),
        row(7),
    ]
}

type CdefPartial<S> = [i16x8<S>; 2];

const fn cdef_cost_weights(len: usize, lane: usize) -> [[i32; 8]; 2] {
    let mut weights = [[0; 8]; 2];
    let mut n = 0;
    while n < len {
        let mirror = if n < len - 1 - n { n } else { len - 1 - n };
        weights[(n + lane) / 8][(n + lane) % 8] = if len == 15 {
            DIV_TABLE[mirror + 1]
        } else if mirror >= 3 {
            DIV_TABLE[8]
        } else {
            DIV_TABLE[2 * mirror + 2]
        };
        n += 1;
    }
    weights
}

#[expect(clippy::inline_always, reason = "measured CDEF direction hot path")]
#[inline(always)]
fn cdef_direction_rows<S: SimdToken>(simd: S, rows: [i16x8<S>; 8]) -> (usize, i32) {
    let zero = i16x8::splat(simd, 0);
    let up = |p: CdefPartial<S>| {
        [
            simd.slide_i16x8::<7>(zero, p[0]),
            simd.slide_i16x8::<7>(p[0], p[1]),
        ]
    };
    let down = |p: CdefPartial<S>| {
        [
            simd.slide_i16x8::<1>(p[0], p[1]),
            simd.slide_i16x8::<1>(p[1], zero),
        ]
    };
    let pairwise_sum =
        |a: i16x8<S>, b: i16x8<S>| simd.unzip_low_i16x8(a, b) + simd.unzip_high_i16x8(a, b);
    let low_four = i16x8::from_slice(simd, &[-1, -1, -1, -1, 0, 0, 0, 0]);
    let (mut partial0, mut partial1, mut partial3) = ([zero; 2], [zero; 2], [zero; 2]);
    let (mut partial4, mut partial5, mut partial7) = ([zero; 2], [zero; 2], [zero; 2]);
    let mut vertical = zero;
    let mut row_sums = [zero; 4];
    for (k, row_sum) in row_sums.iter_mut().enumerate() {
        let (first, second) = (rows[2 * k], rows[2 * k + 1]);
        *row_sum = pairwise_sum(first, second);
        let first_pairs = *row_sum & low_four;
        let second_pairs = simd.slide_i16x8::<4>(*row_sum, zero);
        for (row, pairs) in [(first, first_pairs), (second, second_pairs)] {
            partial0 = down(partial0);
            partial0[1] += row;
            partial4 = up(partial4);
            partial4[0] += row;
            partial1 = down(partial1);
            partial1[1] += pairs;
            partial3 = up(partial3);
            partial3[0] += pairs;
        }
        let both = first + second;
        partial5 = up(partial5);
        partial5[0] += both;
        partial7 = down(partial7);
        partial7[1] += both;
        vertical += both;
    }
    let horizontal = pairwise_sum(
        pairwise_sum(row_sums[0], row_sums[1]),
        pairwise_sum(row_sums[2], row_sums[3]),
    );
    let squares = |half: i16x8<S>| {
        let (low, high) = simd.widen_i16x8(half);
        (low * low, high * high)
    };
    let cost = |partial: CdefPartial<S>, weights: [[i32; 8]; 2]| {
        let weight = |half: usize, at: usize| i32x4::from_slice(simd, &weights[half][at..at + 4]);
        let (a, b) = squares(partial[0]);
        let (c, d) = squares(partial[1]);
        a * weight(0, 0) + b * weight(0, 4) + c * weight(1, 0) + d * weight(1, 4)
    };
    let line_cost = |partial: i16x8<S>| {
        let (a, b) = squares(partial);
        (a + b) * DIV_TABLE[8]
    };
    let pairs = |a: i32x4<S>, b: i32x4<S>| simd.unzip_low_i32x4(a, b) + simd.unzip_high_i32x4(a, b);
    let sums = |[a, b, c, d]: [i32x4<S>; 4]| pairs(pairs(a, b), pairs(c, d));
    let low = sums([
        cost(partial0, const { cdef_cost_weights(15, 1) }),
        cost(partial1, const { cdef_cost_weights(11, 1) }),
        line_cost(horizontal),
        cost(partial3, const { cdef_cost_weights(11, 0) }),
    ]);
    let high = sums([
        cost(partial4, const { cdef_cost_weights(15, 0) }),
        cost(partial5, const { cdef_cost_weights(11, 0) }),
        line_cost(vertical),
        cost(partial7, const { cdef_cost_weights(11, 5) }),
    ]);
    let best = i32x4::splat(simd, low.max(high).reduce_max());
    let first = |costs: i32x4<S>, dirs: [i32; 4]| {
        costs
            .simd_eq(best)
            .select(i32x4::from_slice(simd, &dirs), i32x4::splat(simd, 8))
    };
    let y_dir = (first(low, [0, 1, 2, 3])
        .min(first(high, [4, 5, 6, 7]))
        .reduce_min()
        & 7) as usize;
    let var = [(best - high).to_array(), (best - low).to_array()];
    (y_dir, var[y_dir >> 2][y_dir & 3] >> 10)
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn cdef_direction_avx2(_t: Avx2, rows: [i16x8<Avx2>; 8]) -> (usize, i32) {
        use core::arch::x86_64::{
            __m256i, _mm_add_epi16, _mm_cvtsi128_si32, _mm_hadd_epi16, _mm_max_epi32,
            _mm_shuffle_epi32, _mm256_add_epi16, _mm256_add_epi32, _mm256_bslli_epi128,
            _mm256_bsrli_epi128, _mm256_castsi256_ps, _mm256_castsi256_si128, _mm256_cmpeq_epi32,
            _mm256_extracti128_si256, _mm256_hadd_epi16, _mm256_hadd_epi32, _mm256_madd_epi16,
            _mm256_movemask_ps, _mm256_mullo_epi32, _mm256_permutevar8x32_epi32, _mm256_set_m128i,
            _mm256_set1_epi32, _mm256_setr_epi8, _mm256_setr_epi32, _mm256_shuffle_epi8,
            _mm256_unpackhi_epi16, _mm256_unpacklo_epi16,
        };
        let r: [__m256i; 8] =
            core::array::from_fn(|k| _mm256_set_m128i(rows[7 - k].into(), rows[k].into()));
        let add = _mm256_add_epi16;
        let column = add(add(r[0], r[1]), add(r[2], r[3]));
        let column = _mm_add_epi16(
            _mm256_castsi256_si128(column),
            _mm256_extracti128_si256::<1>(column),
        );
        let quads = _mm256_hadd_epi16(_mm256_hadd_epi16(r[0], r[1]), _mm256_hadd_epi16(r[2], r[3]));
        let row = _mm_hadd_epi16(
            _mm256_castsi256_si128(quads),
            _mm256_extracti128_si256::<1>(quads),
        );
        let lines = _mm256_set_m128i(row, column);
        let lines = _mm256_mullo_epi32(_mm256_madd_epi16(lines, lines), _mm256_set1_epi32(105));
        let shifted = |v: &[__m256i]| -> (__m256i, __m256i) {
            let mut low = v[0];
            let mut high = _mm256_set1_epi32(0);
            macro_rules! step {
                ($k:literal) => {
                    if $k < v.len() {
                        low = add(low, _mm256_bslli_epi128::<{ 2 * $k }>(v[$k]));
                        high = add(high, _mm256_bsrli_epi128::<{ 16 - 2 * $k }>(v[$k]));
                    }
                };
            }
            step!(1);
            step!(2);
            step!(3);
            step!(4);
            step!(5);
            step!(6);
            step!(7);
            (low, high)
        };
        let cost = |(low, high): (__m256i, __m256i), reverse: __m256i, weights: [__m256i; 2]| {
            let high = _mm256_shuffle_epi8(high, reverse);
            let first = _mm256_unpacklo_epi16(low, high);
            let second = _mm256_unpackhi_epi16(low, high);
            _mm256_add_epi32(
                _mm256_mullo_epi32(_mm256_madd_epi16(first, first), weights[0]),
                _mm256_mullo_epi32(_mm256_madd_epi16(second, second), weights[1]),
            )
        };
        let z = -1;
        let diagonal = _mm256_setr_epi8(
            12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1, z, z, 12, 13, 10, 11, 8, 9, 6, 7, 4, 5,
            2, 3, 0, 1, z, z,
        );
        let alternate = _mm256_setr_epi8(
            4, 5, 2, 3, 0, 1, z, z, z, z, z, z, z, z, z, z, 4, 5, 2, 3, 0, 1, z, z, z, z, z, z, z,
            z, z, z,
        );
        let div = |a, b, c, d| _mm256_setr_epi32(a, b, c, d, a, b, c, d);
        let diagonal_weights = [div(840, 420, 280, 210), div(168, 140, 120, 105)];
        let alternate_weights = [div(420, 210, 140, 105), div(105, 105, 105, 105)];
        let diagonals = cost(shifted(&r), diagonal, diagonal_weights);
        let pairs: [__m256i; 4] = core::array::from_fn(|i| _mm256_hadd_epi16(r[i], r[i + 4]));
        let pair_costs = cost(shifted(&pairs), alternate, alternate_weights);
        let columns: [__m256i; 4] = core::array::from_fn(|k| add(r[2 * k], r[2 * k + 1]));
        let column_costs = cost(shifted(&columns), alternate, alternate_weights);
        let sums = _mm256_hadd_epi32(
            _mm256_hadd_epi32(diagonals, pair_costs),
            _mm256_hadd_epi32(column_costs, lines),
        );
        let costs = _mm256_permutevar8x32_epi32(sums, _mm256_setr_epi32(0, 1, 7, 5, 4, 6, 3, 2));
        let max = _mm_max_epi32(
            _mm256_castsi256_si128(costs),
            _mm256_extracti128_si256::<1>(costs),
        );
        let max = _mm_max_epi32(max, _mm_shuffle_epi32::<0x4e>(max));
        let max = _mm_max_epi32(max, _mm_shuffle_epi32::<0xb1>(max));
        let max = _mm_cvtsi128_si32(max);
        let ties = _mm256_cmpeq_epi32(costs, _mm256_set1_epi32(max));
        let best = (_mm256_movemask_ps(_mm256_castsi256_ps(ties)) as u32).trailing_zeros() & 7;
        let opposite = _mm256_permutevar8x32_epi32(costs, _mm256_set1_epi32((best ^ 4) as i32));
        let variance = (max - _mm_cvtsi128_si32(_mm256_castsi256_si128(opposite))) >> 10;
        (best as usize, variance)
    }
);

#[cfg(test)]
pub(crate) fn cdef_constrain(diff: i32, threshold: i32, damping: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let damping_adj = (damping - floor_log2_u32(threshold as u32) as i32).max(0);
    let abs = diff.abs();
    let magnitude = (threshold - (abs >> damping_adj)).clamp(0, abs);
    if diff < 0 { -magnitude } else { magnitude }
}

/// Side length of the padded per-block scratch (`8 + 2 * 2`).
pub const CDEF_PADDED_SIDE: usize = 12;
/// Sample count of the padded per-block scratch (room for any byte-start tap view).
pub const CDEF_PADDED_AREA: usize = u8::MAX as usize + 97;
/// Padded-tap marker for unavailable boundary samples.
pub const CDEF_UNAVAILABLE: u16 = i16::MAX as u16;
/// Blocks in one row segment of the strip scratch.
pub const CDEF_SEGMENT_BLOCKS: usize = 4;
/// Lanes per row of the luma segment scratch (`8 * 4 + 4`).
pub const CDEF_SEGMENT_STRIDE: usize = 8 * CDEF_SEGMENT_BLOCKS + 4;
/// Samples of the luma segment scratch from one block's first lane on.
pub const CDEF_SEGMENT_BLOCK_AREA: usize = u8::MAX as usize + 7 * CDEF_SEGMENT_STRIDE + 8;
/// Lanes per row of the interleaved chroma-pair segment scratch.
pub const CDEF_PAIR_SEGMENT_STRIDE: usize = 8 * CDEF_SEGMENT_BLOCKS + 8;
/// `CDEF_SEGMENT_BLOCK_AREA` for the chroma-pair segment scratch.
pub const CDEF_PAIR_SEGMENT_BLOCK_AREA: usize = u8::MAX as usize + 3 * CDEF_PAIR_SEGMENT_STRIDE + 8;

/// Per-block § 7.18.3 filter constants.
#[derive(Clone, Copy, Debug)]
pub struct CdefBlockFilter {
    /// Bit-depth-scaled (and variance-adjusted for luma) primary strength.
    pub pri_str: i32,
    /// Bit-depth-scaled secondary strength.
    pub sec_str: i32,
    /// § 7.18.1 plane-adjusted damping shift.
    pub damping: i32,
    /// Direction index in `0..8`.
    pub dir: usize,
    /// `BitDepth - 8`.
    pub coeff_shift: u32,
}

type CdefPrimaryOffsets = [[isize; 2]; 2];
type CdefSecondaryOffsets = [[[isize; 2]; 2]; 2];
type CdefTapOffsets = [(CdefPrimaryOffsets, CdefSecondaryOffsets); 8];

const fn cdef_tap_offsets(stride: isize, col_step: isize) -> CdefTapOffsets {
    let mut offsets = [([[0; 2]; 2], [[[0; 2]; 2]; 2]); 8];
    let mut i = 0;
    while i < 96 {
        let (dir, tap, sign_index, slot) = (i / 12, i / 6 % 2, i / 3 % 2, i % 3);
        let sign = if sign_index == 0 { -1 } else { 1 };
        let [dy, dx] = CDEF_DIRECTIONS[[dir, dir + 6, dir + 2][slot] & 7][tap];
        let offset = (sign * dy) as isize * stride + (sign * dx) as isize * col_step;
        if slot == 0 {
            offsets[dir].0[tap][sign_index] = offset;
        } else {
            offsets[dir].1[tap][sign_index][slot - 1] = offset;
        }
        i += 1;
    }
    offsets
}

const CDEF_RELATIVE_OFFSETS: CdefTapOffsets = cdef_tap_offsets(CDEF_PADDED_SIDE as isize, 1);

type CdefTapStarts = [[u8; 12]; 8];

const fn cdef_tap_starts(offsets: &CdefTapOffsets, center: usize) -> CdefTapStarts {
    let mut starts = [[0; 12]; 8];
    let mut i = 0;
    while i < 32 {
        let (dir, tap, sign) = (i / 4, i / 2 % 2, i % 2);
        let (primary, secondary) = &offsets[dir];
        let c = center as isize;
        starts[dir][tap * 2 + sign] = tap_start(c + primary[tap][sign]);
        starts[dir][4 + tap * 4 + sign * 2] = tap_start(c + secondary[tap][sign][0]);
        starts[dir][5 + tap * 4 + sign * 2] = tap_start(c + secondary[tap][sign][1]);
        i += 1;
    }
    starts
}

const fn tap_start(start: isize) -> u8 {
    assert!(0 <= start && start <= u8::MAX as isize);
    start as u8
}

const CDEF_TAP_STARTS: CdefTapStarts =
    cdef_tap_starts(&CDEF_RELATIVE_OFFSETS, 2 * CDEF_PADDED_SIDE + 2);

const CDEF_SEGMENT_TAP_STARTS: CdefTapStarts = cdef_tap_starts(
    &cdef_tap_offsets(CDEF_SEGMENT_STRIDE as isize, 1),
    2 * CDEF_SEGMENT_STRIDE + 2,
);

const CDEF_PAIR_TAP_STARTS: CdefTapStarts = cdef_tap_starts(
    &cdef_tap_offsets(CDEF_PAIR_STRIDE as isize, 2),
    2 * CDEF_PAIR_STRIDE + 4,
);

const CDEF_PAIR_SEGMENT_TAP_STARTS: CdefTapStarts = cdef_tap_starts(
    &cdef_tap_offsets(CDEF_PAIR_SEGMENT_STRIDE as isize, 2),
    2 * CDEF_PAIR_SEGMENT_STRIDE + 4,
);

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_row_pair<S: SimdToken, const STRIDE: usize, const SPAN: usize>(
    simd: S,
    view: &[u16; SPAN],
    row: usize,
) -> Option<u16x16<S>> {
    let first = view.get(row * STRIDE..)?.first_chunk::<8>()?;
    let second = view.get((row + 1) * STRIDE..)?.first_chunk::<8>()?;
    Some(simd.combine_u16x8(
        u16x8::from_slice(simd, first),
        u16x8::from_slice(simd, second),
    ))
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_row_pair_i16<S: SimdToken, const STRIDE: usize, const SPAN: usize>(
    simd: S,
    view: &[u16; SPAN],
    row: usize,
) -> Option<i16x16<S>> {
    Some(cdef_row_pair::<S, STRIDE, SPAN>(simd, view, row)?.bitcast())
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn widen_i8<S: SimdToken>(simd: S, lanes: i8x16<S>) -> i16x16<S> {
    simd.widen_i8x32(simd.combine_i8x16(lanes, lanes)).0
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn widen_u8<S: SimdToken>(simd: S, lanes: u8x16<S>) -> u16x16<S> {
    simd.widen_u8x32(simd.combine_u8x16(lanes, lanes)).0
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn narrow_i16<S: SimdToken>(simd: S, lanes: i16x16<S>) -> i8x16<S> {
    let (low, high) = simd.split_i16x16(lanes);
    simd.saturating_narrow_i16x8(low, high)
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_round<S: SimdToken>(sum: i16x16<S>) -> i16x16<S> {
    (sum + 8 + (sum >> 15)) >> 4
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_store_row_pair<S: SimdToken, const W: usize, T: ReconSample>(
    filtered: u16x16<S>,
    out: &mut [T],
    out_stride: usize,
    row: usize,
    h: usize,
) -> Option<()> {
    if let Some(out) = T::u8_slice_mut(out) {
        let (low, high) = filtered.simd.split_u16x16(filtered);
        return cdef_store_rows::<W, _>(
            filtered.simd.saturating_narrow_u16x8(low, high).to_array(),
            out,
            out_stride,
            row,
            h,
        );
    }
    cdef_store_rows::<W, _>(
        filtered.to_array(),
        T::u16_slice_mut(out)?,
        out_stride,
        row,
        h,
    )
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_store_rows<const W: usize, E: Copy>(
    lanes: [E; 16],
    out: &mut [E],
    out_stride: usize,
    row: usize,
    h: usize,
) -> Option<()> {
    cdef_output_row::<W, E>(out, out_stride, row)?.copy_from_slice(&lanes[..W]); // splot-copy-ok: publish paired SIMD-filtered rows into output
    if row + 1 < h {
        cdef_output_row::<W, E>(out, out_stride, row + 1)?.copy_from_slice(&lanes[8..8 + W]); // splot-copy-ok: publish paired SIMD-filtered rows into output
    }
    Some(())
}

macro_rules! for_each_row_pair {
    ([$($first:literal),*], $rows:expr, $h:expr, |$row:ident| $body:block) => {
        $({
            let $row: usize = $first;
            if $row < $rows && $row < $h {
                $body?;
            }
        })*
    };
}

#[derive(Clone, Copy)]
struct CdefConstrain<S: SimdToken> {
    threshold: u16x16<S>,
    shift: u32,
}

impl<S: SimdToken> CdefConstrain<S> {
    fn new(simd: S, threshold: i32, damping: i32) -> Self {
        Self {
            threshold: u16x16::splat(simd, threshold as u16),
            shift: constrain_damping_adj(threshold, damping) as u32,
        }
    }

    #[expect(clippy::inline_always, reason = "measured CDEF hot path")]
    #[inline(always)]
    fn apply<const BOUNDARY: bool>(self, diff: i16x16<S>) -> i16x16<S> {
        #[cfg(target_arch = "x86_64")]
        if BOUNDARY && let Some(t) = diff.simd.level().as_avx2() {
            use core::arch::x86_64::*;
            use fearless_simd::SimdInto;
            fearless_simd::kernel!(
                /// Clip the unsigned magnitude once, then restore the difference sign.
                #[inline]
                fn constrain(_t: Avx2, diff: __m256i, threshold: __m256i, shift: u32) -> __m256i {
                    let magnitude = _mm256_abs_epi16(diff);
                    let decay = _mm256_srl_epi16(magnitude, _mm_cvtsi32_si128(shift as i32));
                    let limit = _mm256_subs_epu16(threshold, decay);
                    _mm256_sign_epi16(_mm256_min_epu16(magnitude, limit), diff)
                }
            );
            return constrain(t, diff.into(), self.threshold.into(), self.shift)
                .simd_into(diff.simd);
        }
        let clip = self
            .threshold
            .saturating_sub(diff.abs().bitcast::<u16x16<S>>() >> self.shift)
            .bitcast::<i16x16<S>>();
        diff.min(clip).max(-clip)
    }
}

type CdefTapViews<'a, E, const SPAN: usize> =
    (&'a [E; SPAN], [&'a [E; SPAN]; 4], [&'a [E; SPAN]; 8]);

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_tap_views<
    'a,
    E,
    const STRIDE: usize,
    const CENTER: usize,
    const SPAN: usize,
    const AREA: usize,
    const PRI: bool,
    const SEC: bool,
>(
    pad: &'a [E; AREA],
    dir: usize,
    starts: &CdefTapStarts,
) -> Option<CdefTapViews<'a, E, SPAN>> {
    const { assert!(u8::MAX as usize + SPAN <= AREA) };
    let starts = &starts[dir & 7];
    let view =
        |tap: usize| -> Option<&[E; SPAN]> { pad.get(usize::from(starts[tap])..)?.first_chunk() };
    let center_view = pad.get(2 * STRIDE + CENTER..)?.first_chunk()?;
    let pri_views = if PRI {
        [view(0)?, view(1)?, view(2)?, view(3)?]
    } else {
        [center_view; 4]
    };
    let sec_views = if SEC {
        [
            view(4)?,
            view(5)?,
            view(6)?,
            view(7)?,
            view(8)?,
            view(9)?,
            view(10)?,
            view(11)?,
        ]
    } else {
        [center_view; 8]
    };
    Some((center_view, pri_views, sec_views))
}

type CdefRowsArgs<'a, const AREA: usize, T> = (
    &'a [u16; AREA],
    usize,
    &'a CdefBlockFilter,
    &'a CdefTapStarts,
    &'a mut [T],
    usize,
);

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_filter_rows<
    S: SimdToken,
    T: ReconSample,
    const W: usize,
    const HAS_UNAVAILABLE: bool,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const SPAN: usize,
    const AREA: usize,
    const PRI: bool,
    const SEC: bool,
>(
    simd: S,
    (pad, h, filter, starts, out, out_stride): CdefRowsArgs<'_, AREA, T>,
) -> Option<()> {
    let (center_view, pri_views, sec_views) =
        cdef_tap_views::<_, STRIDE, CENTER, SPAN, AREA, PRI, SEC>(pad, filter.dir, starts)?;
    let pri_taps = cdef_primary_taps(filter.pri_str, filter.coeff_shift).map(|tap| tap as i16);
    let pri = CdefConstrain::new(simd, filter.pri_str, filter.damping);
    let sec = CdefConstrain::new(simd, filter.sec_str, filter.damping);
    let unavailable = i16x16::splat(simd, CDEF_UNAVAILABLE as i16);
    let pair = |view, row| cdef_row_pair_i16::<S, STRIDE, SPAN>(simd, view, row);
    for_each_row_pair!([0, 2, 4, 6], ROWS, h, |row| {
        let center = pair(center_view, row)?;
        let mut sum = i16x16::splat(simd, 0);
        let (mut min, mut max) = (center, center);
        macro_rules! add_pair {
            ($a:expr, $b:expr, $c:expr, $w:expr) => {{
                let (first, second) = (pair($a, row)?, pair($b, row)?);
                if PRI && SEC {
                    min = min.min(first).min(second);
                    let (fm, sm) = if HAS_UNAVAILABLE {
                        (
                            first.simd_eq(unavailable).select(center, first),
                            second.simd_eq(unavailable).select(center, second),
                        )
                    } else {
                        (first, second)
                    };
                    max = max.max(fm).max(sm);
                }
                let taps = $c.apply::<HAS_UNAVAILABLE>(first - center)
                    + $c.apply::<HAS_UNAVAILABLE>(second - center);
                sum += taps * $w;
            }};
        }
        if PRI {
            add_pair!(pri_views[0], pri_views[1], pri, pri_taps[0]);
            add_pair!(pri_views[2], pri_views[3], pri, pri_taps[1]);
        }
        if SEC {
            add_pair!(sec_views[0], sec_views[1], sec, 2i16);
            add_pair!(sec_views[2], sec_views[3], sec, 2i16);
            add_pair!(sec_views[4], sec_views[5], sec, 1i16);
            add_pair!(sec_views[6], sec_views[7], sec, 1i16);
        }
        let mut filtered = center + cdef_round(sum);
        if PRI && SEC {
            filtered = filtered.max(min).min(max);
        }
        cdef_store_row_pair::<S, W, _>(filtered.bitcast(), out, out_stride, row, h)
    });
    Some(())
}

#[derive(Clone, Copy)]
struct CdefConstrain8<S: SimdToken> {
    threshold: u8x16<S>,
    shift: u32,
}

impl<S: SimdToken> CdefConstrain8<S> {
    fn new(simd: S, threshold: i32, damping: i32) -> Self {
        Self {
            threshold: u8x16::splat(simd, threshold as u8),
            shift: constrain_damping_adj(threshold, damping) as u32,
        }
    }

    #[expect(clippy::inline_always, reason = "measured CDEF hot path")]
    #[inline(always)]
    fn apply(self, tap: u8x16<S>, center: u8x16<S>) -> i8x16<S> {
        let diff = tap.max(center) - tap.min(center);
        let clip = self.threshold.saturating_sub(diff >> self.shift);
        let magnitude = diff.min(clip).bitcast::<i8x16<S>>();
        tap.simd_lt(center).select(-magnitude, magnitude)
    }

    #[expect(clippy::inline_always, reason = "measured CDEF hot path")]
    #[inline(always)]
    fn apply_diff(self, diff: i8x16<S>) -> i8x16<S> {
        let magnitude = diff.abs().bitcast::<u8x16<S>>();
        let clip = self
            .threshold
            .saturating_sub(magnitude >> self.shift)
            .bitcast::<i8x16<S>>();
        diff.min(clip).max(-clip)
    }
}

fn cdef_u8_lanes_fit(filter: &CdefBlockFilter) -> bool {
    [filter.pri_str, filter.sec_str]
        .into_iter()
        .all(|strength| {
            (0..64).contains(&strength) && constrain_damping_adj(strength, filter.damping) < 8
        })
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_filter_rows_8bit<
    S: SimdToken,
    T: ReconSample,
    const W: usize,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const SPAN: usize,
    const AREA: usize,
    const PRI: bool,
    const SEC: bool,
>(
    simd: S,
    (pad, h, filter, starts, out, out_stride): CdefRowsArgs<'_, AREA, T>,
    base: u16,
) -> Option<()> {
    let (center_view, pri_views, sec_views) =
        cdef_tap_views::<_, STRIDE, CENTER, SPAN, AREA, PRI, SEC>(pad, filter.dir, starts)?;
    let pri_taps = cdef_primary_taps(filter.pri_str, filter.coeff_shift).map(|tap| tap as i16);
    let sec_taps = [2i16, 1];
    let pri = CdefConstrain8::new(simd, filter.pri_str, filter.damping);
    let sec = CdefConstrain8::new(simd, filter.sec_str, filter.damping);
    let base_u8 = u8x16::splat(simd, base as u8);
    let pair = |view: &[u16; SPAN], row: usize| -> Option<u8x16<S>> {
        let lanes = cdef_row_pair::<S, STRIDE, SPAN>(simd, view, row)?;
        let (low, high) = simd.split_u16x16(lanes);
        Some(simd.narrow_u16x8(low, high) - base_u8)
    };
    for_each_row_pair!([0, 2, 4, 6], ROWS, h, |row| {
        let center = pair(center_view, row)?;
        let mut sum = i16x16::splat(simd, 0);
        let (mut min, mut max) = (center, center);
        macro_rules! add_pair {
            ($first:expr, $second:expr, $constrain:expr, $weight:expr) => {{
                let first = pair($first, row)?;
                let second = pair($second, row)?;
                if PRI && SEC {
                    min = min.min(first).min(second);
                    max = max.max(first).max(second);
                }
                let taps = $constrain.apply(first, center) + $constrain.apply(second, center);
                sum += widen_i8(simd, taps) * $weight;
            }};
        }
        if PRI {
            add_pair!(pri_views[0], pri_views[1], pri, pri_taps[0]);
            add_pair!(pri_views[2], pri_views[3], pri, pri_taps[1]);
        }
        if SEC {
            add_pair!(sec_views[0], sec_views[1], sec, sec_taps[0]);
            add_pair!(sec_views[2], sec_views[3], sec, sec_taps[0]);
            add_pair!(sec_views[4], sec_views[5], sec, sec_taps[1]);
            add_pair!(sec_views[6], sec_views[7], sec, sec_taps[1]);
        }
        let filtered = widen_u8(simd, center).bitcast::<i16x16<S>>() + cdef_round(sum);
        let filtered = if PRI && SEC {
            let filtered = filtered
                .max(i16x16::splat(simd, 0))
                .min(i16x16::splat(simd, 255));
            let (low, high) = simd.split_u16x16(filtered.bitcast());
            let clipped = simd.narrow_u16x8(low, high).max(min).min(max);
            widen_u8(simd, clipped) + base
        } else {
            (filtered + base as i16).bitcast()
        };
        cdef_store_row_pair::<S, W, _>(filtered, out, out_stride, row, h)
    });
    Some(())
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_output_row<const W: usize, E>(
    out: &mut [E],
    stride: usize,
    row: usize,
) -> Option<&mut [E; W]> {
    out.get_mut(row.checked_mul(stride)?..)?.first_chunk_mut()
}

macro_rules! cdef_by_families {
    ($filter:expr, $kernel:ident::<$($generic:tt),*>($($arg:expr),*), $none:expr) => {
        match ($filter.pri_str != 0, $filter.sec_str != 0) {
            (true, true) => $kernel::<$($generic),*, true, true>($($arg),*),
            (true, false) => $kernel::<$($generic),*, true, false>($($arg),*),
            (false, true) => $kernel::<$($generic),*, false, true>($($arg),*),
            (false, false) => $none,
        }
    };
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_copy_centre_rows<
    S: SimdToken,
    const W: usize,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const AREA: usize,
    T: ReconSample,
>(
    simd: S,
    pad: &[u16; AREA],
    h: usize,
    out: &mut [T],
    out_stride: usize,
) -> Option<()> {
    for row in 0..h.min(ROWS) {
        let start = (2 + row) * STRIDE + CENTER;
        let center = pad.get(start..)?.first_chunk::<W>()?;
        if let Some(out) = T::u8_slice_mut(&mut *out) {
            let mut lanes = [0u16; 8];
            lanes.get_mut(..W)?.copy_from_slice(center); // splot-copy-ok: zero-padded lane group
            let lanes = u16x8::load_array(simd, lanes);
            if simd.any_true_mask16x8(lanes.simd_gt(u16x8::splat(simd, 255))) {
                return None;
            }
            let bytes = simd.narrow_u16x8(lanes, lanes).bitcast::<u8x16<S>>();
            let out = cdef_output_row::<W, u8>(out, out_stride, row)?;
            out.copy_from_slice(bytes.as_slice().get(..W)?); // splot-copy-ok: the group's own lanes
        } else {
            let out = T::u16_slice_mut(&mut *out)?;
            cdef_output_row::<W, u16>(out, out_stride, row)?.copy_from_slice(center); // splot-copy-ok: unfiltered block keeps its centre samples
        }
    }
    Some(())
}

pub(super) fn cdef_diffs_fit(filter: &CdefBlockFilter, limit: i32) -> bool {
    [filter.pri_str, filter.sec_str]
        .into_iter()
        .all(|strength| {
            (0..64).contains(&strength)
                && strength << constrain_damping_adj(strength, filter.damping) <= limit
        })
}

fn cdef_i8_diffs_fit(filter: &CdefBlockFilter) -> bool {
    cdef_diffs_fit(filter, 127)
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_filter_rows_diff8<
    S: SimdToken,
    T: ReconSample,
    const W: usize,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const SPAN: usize,
    const AREA: usize,
    const PRI: bool,
    const SEC: bool,
>(
    simd: S,
    (pad, h, filter, starts, out, out_stride): CdefRowsArgs<'_, AREA, T>,
) -> Option<()> {
    let (center_view, pri_views, sec_views) =
        cdef_tap_views::<_, STRIDE, CENTER, SPAN, AREA, PRI, SEC>(pad, filter.dir, starts)?;
    let pri_taps = cdef_primary_taps(filter.pri_str, filter.coeff_shift).map(|tap| tap as i16);
    let sec_taps = [2i16, 1];
    let pri = CdefConstrain8::new(simd, filter.pri_str, filter.damping);
    let sec = CdefConstrain8::new(simd, filter.sec_str, filter.damping);
    let pair = |view, row| cdef_row_pair_i16::<S, STRIDE, SPAN>(simd, view, row);
    for_each_row_pair!([0, 2, 4, 6], ROWS, h, |row| {
        let center = pair(center_view, row)?;
        let mut sum = i16x16::splat(simd, 0);
        let (mut min, mut max) = (i8x16::splat(simd, 0), i8x16::splat(simd, 0));
        macro_rules! add_pair {
            ($first:expr, $second:expr, $constrain:expr, $weight:expr) => {{
                let first = narrow_i16(simd, pair($first, row)? - center);
                let second = narrow_i16(simd, pair($second, row)? - center);
                if PRI && SEC {
                    min = min.min(first).min(second);
                    max = max.max(first).max(second);
                }
                let taps = $constrain.apply_diff(first) + $constrain.apply_diff(second);
                sum += widen_i8(simd, taps) * $weight;
            }};
        }
        if PRI {
            add_pair!(pri_views[0], pri_views[1], pri, pri_taps[0]);
            add_pair!(pri_views[2], pri_views[3], pri, pri_taps[1]);
        }
        if SEC {
            add_pair!(sec_views[0], sec_views[1], sec, sec_taps[0]);
            add_pair!(sec_views[2], sec_views[3], sec, sec_taps[0]);
            add_pair!(sec_views[4], sec_views[5], sec, sec_taps[1]);
            add_pair!(sec_views[6], sec_views[7], sec, sec_taps[1]);
        }
        let offset = cdef_round(sum);
        let filtered = if PRI && SEC {
            let (low, high) = simd.split_i16x16(offset);
            let offset = simd.narrow_i16x8(low, high).max(min).min(max);
            center + widen_i8(simd, offset)
        } else {
            center + offset
        };
        cdef_store_row_pair::<S, W, _>(filtered.bitcast(), out, out_stride, row, h)
    });
    Some(())
}

const CDEF_LINEAR: u8 = 2;
const CDEF_CLAMPED: u8 = 1;
const CDEF_GENERAL: u8 = 0;

#[cfg(test)]
fn cdef_window_mode(filter: &CdefBlockFilter, range: i32) -> u8 {
    let (mut linear, mut clamped) = (true, true);
    for strength in [filter.pri_str, filter.sec_str] {
        if strength != 0 {
            let reduced = shr_or_zero(range, constrain_damping_adj(strength, filter.damping));
            linear &= strength > 0 && range + reduced <= strength;
            clamped &= strength > 0 && reduced == 0;
        }
    }
    if linear {
        CDEF_LINEAR
    } else if clamped {
        CDEF_CLAMPED
    } else {
        CDEF_GENERAL
    }
}

fn shr_or_zero(value: i32, shift: i32) -> i32 {
    u32::try_from(shift)
        .ok()
        .and_then(|shift| value.checked_shr(shift))
        .unwrap_or(0)
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_filter_rows_clamped<
    S: SimdToken,
    T: ReconSample,
    const W: usize,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const SPAN: usize,
    const AREA: usize,
    const CLAMP: bool,
    const PRI: bool,
    const SEC: bool,
>(
    simd: S,
    (pad, h, filter, starts, out, out_stride): CdefRowsArgs<'_, AREA, T>,
) -> Option<()> {
    let (center_view, pri_views, sec_views) =
        cdef_tap_views::<_, STRIDE, CENTER, SPAN, AREA, PRI, SEC>(pad, filter.dir, starts)?;
    let pri_taps = cdef_primary_taps(filter.pri_str, filter.coeff_shift).map(|tap| tap as i16);
    let sec_taps = [2i16, 1];
    let weight = -12 * (i16::from(PRI) + i16::from(SEC));
    let (pri_str, sec_str) = (filter.pri_str as i16, filter.sec_str as i16);
    let pair = |view, row| cdef_row_pair_i16::<S, STRIDE, SPAN>(simd, view, row);
    for_each_row_pair!([0, 2, 4, 6], ROWS, h, |row| {
        let center = pair(center_view, row)?;
        let mut sum = center * weight;
        let (mut min, mut max) = (center, center);
        macro_rules! add_pair {
            ($first:expr, $second:expr, $weight:expr, $strength:expr) => {{
                let first = pair($first, row)?;
                let second = pair($second, row)?;
                if PRI && SEC {
                    min = min.min(first).min(second);
                    max = max.max(first).max(second);
                }
                let (first, second) = if CLAMP {
                    let (low, high) = (center - $strength, center + $strength);
                    (first.max(low).min(high), second.max(low).min(high))
                } else {
                    (first, second)
                };
                sum += (first + second) * $weight;
            }};
        }
        if PRI {
            add_pair!(pri_views[0], pri_views[1], pri_taps[0], pri_str);
            add_pair!(pri_views[2], pri_views[3], pri_taps[1], pri_str);
        }
        if SEC {
            add_pair!(sec_views[0], sec_views[1], sec_taps[0], sec_str);
            add_pair!(sec_views[2], sec_views[3], sec_taps[0], sec_str);
            add_pair!(sec_views[4], sec_views[5], sec_taps[1], sec_str);
            add_pair!(sec_views[6], sec_views[7], sec_taps[1], sec_str);
        }
        let mut filtered = center + cdef_round(sum);
        if PRI && SEC {
            filtered = filtered.max(min).min(max);
        }
        cdef_store_row_pair::<S, W, _>(filtered.bitcast(), out, out_stride, row, h)
    });
    Some(())
}

#[inline(always)]
fn cdef_filter_block_rows<
    S: SimdToken,
    T: ReconSample,
    const W: usize,
    const HAS_UNAVAILABLE: bool,
    const STRIDE: usize,
    const CENTER: usize,
    const ROWS: usize,
    const SPAN: usize,
    const AREA: usize,
>(
    simd: S,
    (pad, h, filter, starts, out, out_stride): CdefRowsArgs<'_, AREA, T>,
    i8_diffs: bool,
) -> Option<()> {
    macro_rules! copy {
        () => {
            cdef_copy_centre_rows::<S, W, STRIDE, CENTER, ROWS, AREA, _>(
                simd, pad, h, out, out_stride,
            )
        };
    }
    let args = (pad, h, filter, starts, &mut *out, out_stride);
    if !HAS_UNAVAILABLE && filter.coeff_shift == 0 && cdef_u8_lanes_fit(filter) {
        return cdef_by_families!(
            filter,
            cdef_filter_rows_8bit::<S, _, W, STRIDE, CENTER, ROWS, SPAN, AREA>(simd, args, 0),
            copy!()
        );
    }
    if !HAS_UNAVAILABLE && filter.coeff_shift > 0 && i8_diffs {
        return cdef_by_families!(
            filter,
            cdef_filter_rows_diff8::<S, _, W, STRIDE, CENTER, ROWS, SPAN, AREA>(simd, args),
            copy!()
        );
    }
    cdef_by_families!(
        filter,
        cdef_filter_rows::<S, _, W, HAS_UNAVAILABLE, STRIDE, CENTER, ROWS, SPAN, AREA>(simd, args),
        copy!()
    )
}

enum CdefOutMut<'a> {
    U8(&'a mut [u8]),
    U16(&'a mut [u16]),
}

/// SIMD CDEF filtering for an interior block written to an already-validated output view.
#[doc(hidden)]
#[inline]
pub fn cdef_filter_block_interior_to_valid_stride_with<T: ReconSample>(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
    w: usize,
    h: usize,
    filter: &CdefBlockFilter,
    out: &mut [T],
    out_stride: usize,
) -> bool {
    cdef_filter_block_with::<T, false>(backend, pad, (w, h), filter, (out, out_stride))
}

/// SIMD CDEF filtering for a padded boundary block using `backend`.
#[doc(hidden)]
#[inline]
pub fn cdef_filter_block_boundary_to_valid_stride_with<T: ReconSample>(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
    w: usize,
    h: usize,
    filter: &CdefBlockFilter,
    out: &mut [T],
    out_stride: usize,
) -> bool {
    cdef_filter_block_with::<T, true>(backend, pad, (w, h), filter, (out, out_stride))
}

#[inline]
fn cdef_filter_block_with<T: ReconSample, const HAS_UNAVAILABLE: bool>(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
    size: (usize, usize),
    filter: &CdefBlockFilter,
    (out, out_stride): (&mut [T], usize),
) -> bool {
    let out = if size_of::<T>() == 1 {
        T::u8_slice_mut(out).map(CdefOutMut::U8)
    } else {
        T::u16_slice_mut(out).map(CdefOutMut::U16)
    };
    out.is_some_and(|out| {
        splot_core::with_simd!(backend, simd => {
            cdef_filter_block_to_valid_stride_simd::<_, HAS_UNAVAILABLE>(
                simd, pad, size, filter, (out, out_stride),
            )
        })
        .is_some()
    })
}

fn cdef_filter_block_to_valid_stride_simd<S: SimdToken, const HAS_UNAVAILABLE: bool>(
    simd: S,
    pad: &[u16; CDEF_PADDED_AREA],
    (w, h): (usize, usize),
    filter: &CdefBlockFilter,
    (out, out_stride): (CdefOutMut<'_>, usize),
) -> Option<()> {
    splot_core::in_scope!(simd, {
        const SIDE: usize = CDEF_PADDED_SIDE;
        const AREA: usize = CDEF_PADDED_AREA;
        let (w, h) = (w.min(8), h.min(8));
        if w == 0 {
            return None;
        }
        let mut block = [0u16; 64];
        let args = (pad, h, filter, &CDEF_TAP_STARTS, &mut block[..], 8);
        cdef_filter_block_rows::<_, _, 8, HAS_UNAVAILABLE, SIDE, 2, 8, { 7 * SIDE + 8 }, AREA>(
            simd,
            args,
            cdef_i8_diffs_fit(filter),
        )?;
        let unfiltered = filter.pri_str == 0 && filter.sec_str == 0;
        let rows = block.as_chunks::<8>().0.iter().enumerate().take(h);
        match out {
            CdefOutMut::U8(out) => {
                for (row, lanes) in rows {
                    let mut lanes = u16x8::load_array(simd, *lanes);
                    if unfiltered {
                        let group = u16x8::splat(simd, w as u16);
                        let lane = u16x8::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7]);
                        lanes = lane.simd_lt(group).select(lanes, u16x8::splat(simd, 0));
                        if simd.any_true_mask16x8(lanes.simd_gt(u16x8::splat(simd, 255))) {
                            return None;
                        }
                    }
                    let bytes = simd.saturating_narrow_u16x8(lanes, lanes);
                    let row_out = out.get_mut(row.checked_mul(out_stride)?..)?;
                    cdef_publish_row(bytes.as_slice().first_chunk()?, w, row_out)?;
                }
            }
            CdefOutMut::U16(out) => {
                for (row, lanes) in rows {
                    cdef_publish_row(lanes, w, out.get_mut(row.checked_mul(out_stride)?..)?)?;
                }
            }
        }
        Some(())
    })
}

#[allow(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
fn cdef_publish_row<E: Copy>(lanes: &[E; 8], w: usize, out: &mut [E]) -> Option<()> {
    match w {
        8 => *out.first_chunk_mut::<8>()? = *lanes,
        4 => *out.first_chunk_mut::<4>()? = *lanes.first_chunk()?,
        _ => out.get_mut(..w)?.copy_from_slice(lanes.get(..w)?), // splot-copy-ok: keep the block's columns inside the plane
    }
    Some(())
}

/// Lanes per padded row of the interleaved chroma-pair scratch consumed by.
pub const CDEF_PAIR_STRIDE: usize = 16;

/// Sample count of one interleaved chroma-pair filter result: four rows of four U and four V samples, U and V alternating.
pub const CDEF_PAIR_OUTPUT: usize = 32;

/// Variant of `cdef_filter_block_chroma_pair_with` using the caller's startup-selected SIMD backend `backend`.
#[inline]
pub fn cdef_filter_block_chroma_pair_with(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
    h: usize,
    filter: &CdefBlockFilter,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    splot_core::with_simd!(backend, simd => {
        cdef_filter_block_chroma_pair_rows(simd, pad, h, filter, out)
    })
}

fn cdef_filter_block_chroma_pair_rows<S: SimdToken>(
    simd: S,
    pad: &[u16; CDEF_PADDED_AREA],
    h: usize,
    filter: &CdefBlockFilter,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    splot_core::in_scope!(simd, {
        if h > 4 {
            return false;
        }
        let args = (pad, h, filter, &CDEF_PAIR_TAP_STARTS, &mut out[..], 8);
        cdef_filter_block_rows::<
            _,
            _,
            8,
            false,
            CDEF_PAIR_STRIDE,
            4,
            4,
            { 3 * CDEF_PAIR_STRIDE + 8 },
            CDEF_PADDED_AREA,
        >(simd, args, cdef_i8_diffs_fit(filter))
        .is_some()
    })
}

#[cfg(any(test, feature = "test-oracle"))]
mod oracle;
mod segment;
#[cfg(any(test, feature = "test-oracle"))]
pub use oracle::{CdefSampleTaps, CdefTap, cdef_direction, cdef_filter_sample};
pub use segment::{
    CdefLumaSegment, CdefPairSegment, CdefSegmentBlock, CdefSegmentOutput, CdefStrengths,
    CdefUnitFilters, cdef_filter_segment_with, cdef_publish_chroma_pair_with,
};

/// Returns whether every sample in `samples` equals `value`, or `None` when fewer than 16 samples.
#[inline]
pub fn cdef_row_holds_value_with<S: ReconSample>(
    backend: SimdBackend,
    samples: &[S],
    value: u16,
) -> Option<bool> {
    macro_rules! check {
        ($vec:ident, $any:ident, $slice:expr, $val:expr) => {
            splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
                let target = $vec::splat(simd, $val);
                let mut diff = $vec::load_array_ref(simd, $slice.last_chunk::<16>()?) ^ target;
                for chunk in $slice[..$slice.len() - 1].as_chunks::<16>().0 {
                    diff |= $vec::load_array_ref(simd, chunk) ^ target;
                }
                Some(!simd.$any(diff.simd_ne($vec::splat(simd, 0))))
            }))
        };
    }
    if let Some(samples) = S::u16_slice(samples) {
        check!(u16x16, any_true_mask16x16, samples, value)
    } else if let Some(samples) = S::u8_slice(samples) {
        let Ok(value) = u8::try_from(value) else {
            return (samples.len() >= 16).then_some(false);
        };
        check!(u8x16, any_true_mask8x16, samples, value)
    } else {
        None
    }
}

/// Returns whether each of the `PLANES` interleaved planes in a `ROWS`x`WIDTH` (`WIDTH <= 16`)
/// window of padded CDEF scratch `pad` (stride `STRIDE`) is completely flat.
#[inline]
pub fn cdef_window_flat_with<
    const STRIDE: usize,
    const ROWS: usize,
    const WIDTH: usize,
    const PLANES: usize,
>(
    backend: SimdBackend,
    pad: &[u16; CDEF_PADDED_AREA],
) -> bool {
    const {
        let end = (ROWS - 1) * STRIDE + 16;
        assert!(ROWS > 0 && PLANES > 0 && WIDTH >= PLANES && WIDTH <= 16 && WIDTH <= STRIDE);
        assert!(end <= CDEF_PADDED_AREA);
    }
    let last = (ROWS - 1) * STRIDE;
    if WIDTH.is_multiple_of(PLANES)
        && (pad[last + WIDTH - PLANES..last + WIDTH] != pad[..PLANES]
            || pad[last..last + PLANES] != pad[WIDTH - PLANES..WIDTH])
    {
        return false;
    }
    let lanes: [u16; 16] = core::array::from_fn(|lane| pad[lane % PLANES]);
    let width: [u16; 16] = core::array::from_fn(|lane| if lane < WIDTH { u16::MAX } else { 0 });
    splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        let lanes = u16x16::from_slice(simd, &lanes);
        let diff = (0..ROWS).fold(u16x16::splat(simd, 0), |diff, row| {
            diff | (u16x16::from_slice(simd, &pad[row * STRIDE..row * STRIDE + 16]) ^ lanes)
        });
        (diff & u16x16::from_slice(simd, &width))
            .simd_eq(u16x16::splat(simd, 0))
            .all_true()
    }))
}

/// Interleaves an interior 4x4 chroma pair (8x8 tap window) from `u_samples` and `v_samples`
/// starting at `base` (row stride `stride`) into `pad` at `CDEF_PAIR_STRIDE` lanes per row.
#[inline(never)]
pub fn cdef_gather_chroma_pair_with<T: ReconSample>(
    backend: SimdBackend,
    u_samples: &[T],
    v_samples: &[T],
    mut base: usize,
    stride: usize,
    pad: &mut [u16; CDEF_PADDED_AREA],
) -> bool {
    const CHROMA_PAIR_SPAN: usize = 8;
    splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
        for row in 0..CHROMA_PAIR_SPAN {
            let (Some(u_row), Some(v_row), Some(lanes)) = (
                u_samples.get(base..).and_then(<[T]>::first_chunk::<CHROMA_PAIR_SPAN>),
                v_samples.get(base..).and_then(<[T]>::first_chunk::<CHROMA_PAIR_SPAN>),
                pad.get_mut(row * CDEF_PAIR_STRIDE..)
                    .and_then(<[u16]>::first_chunk_mut::<{ 2 * CHROMA_PAIR_SPAN }>),
            ) else {
                return false;
            };
            if let (Some(u), Some(v)) = (T::u8_slice(u_row), T::u8_slice(v_row)) {
                let bytes = |row: &[u8]| {
                    let word = row.first_chunk::<8>().map_or(0, |r| u64::from_le_bytes(*r));
                    u64x2::load_array(simd, [word, 0]).bitcast::<u8x16<_>>()
                };
                let (low, high) = simd.widen_u8x16(simd.zip_low_u8x16(bytes(u), bytes(v)));
                *lanes = simd.combine_u16x8(low, high).into();
            } else if let (Some(u), Some(v)) = (T::u16_slice(u_row), T::u16_slice(v_row)) {
                let (u, v) = (u16x8::from_slice(simd, u), u16x8::from_slice(simd, v));
                *lanes = simd
                    .combine_u16x8(simd.zip_low_u16x8(u, v), simd.zip_high_u16x8(u, v))
                    .into();
            } else {
                return false;
            }
            base += stride;
        }
        true
    }))
}

/// Widens `rows` rows of `span` samples (1 to 12), `stride` apart from `samples[first]` on, into
/// `pad` from lane `at` on; `false` when either side cannot hold them.
#[inline]
pub fn cdef_gather_rows_with<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    stride: usize,
    pad: &mut [u16; CDEF_PADDED_AREA],
    (first, at): (usize, usize),
    (span, rows): (usize, usize),
) -> bool {
    fn copy<const HALF: usize, T: ReconSample>(
        backend: SimdBackend,
        (samples, stride): (&[T], usize),
        pad: &mut [u16],
        (span, rows): (usize, usize),
    ) -> Option<()> {
        splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
            for row in 0..rows {
                let src = samples.get(row * stride..)?.get(..span)?;
                let dst = pad.get_mut(row * CDEF_PADDED_SIDE..)?.get_mut(..span)?;
                if let Some(words) = T::u16_slice(src) {
                    *dst.first_chunk_mut::<HALF>()? = *words.first_chunk()?;
                    *dst.last_chunk_mut::<HALF>()? = *words.last_chunk()?;
                } else {
                    let bytes = T::u8_slice(src)?;
                    let mut ends = [[0u8; 8]; 2];
                    *ends[0].first_chunk_mut::<HALF>()? = *bytes.first_chunk()?;
                    *ends[1].first_chunk_mut::<HALF>()? = *bytes.last_chunk()?;
                    let ends = u64x2::load_array(simd, ends.map(u64::from_le_bytes));
                    let (head, tail) = simd.widen_u8x16(ends.bitcast::<u8x16<_>>());
                    *dst.first_chunk_mut::<HALF>()? = *head.as_slice().first_chunk()?;
                    *dst.last_chunk_mut::<HALF>()? = *tail.as_slice().first_chunk()?;
                }
            }
            Some(())
        }))
    }
    let (Some(samples), Some(pad)) = (samples.get(first..), pad.get_mut(at..)) else {
        return false;
    };
    let (source, size) = ((samples, stride), (span, rows));
    match span {
        8..=12 => copy::<8, T>(backend, source, pad, size),
        4..=7 => copy::<4, T>(backend, source, pad, size),
        2..=3 => copy::<2, T>(backend, source, pad, size),
        1 => copy::<1, T>(backend, source, pad, size),
        _ => None,
    }
    .is_some()
}

const fn constrain_damping_adj(threshold: i32, damping: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let adj = damping - floor_log2_u32(threshold as u32) as i32;
    if adj < 0 { 0 } else { adj }
}

#[cfg(test)]
mod tests {
    use super::oracle::{constrain_with_adj, reference_sample};
    use super::*;

    fn lcg(state: &mut u32) -> u32 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *state
    }

    pub(super) fn selected_route(backend: SimdBackend, variant: &str) -> bool {
        #[cfg(target_arch = "x86_64")]
        if backend.avx2_token().is_some() {
            return variant == "native";
        }
        let _ = backend;
        variant == "generic"
    }

    pub(super) fn checked_alias<S: ?Sized, R>(
        label: &str,
        alias: Option<String>,
        fixture: &crate::kernel_timing::Fixture<'_>,
        state: &mut S,
        mut run: impl FnMut(&mut S) -> R,
        check: impl Fn(&S, R),
    ) {
        use crate::kernel_timing::{checked_case, selected_case};
        checked_case(label, fixture, state, &mut run, &check);
        if let Some(alias) = alias
            && (std::env::var_os("SPLOT_KERNEL_LIST").is_some() || !selected_case(label))
        {
            checked_case(&alias, fixture, state, run, check);
        }
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_cdef_direction() {
        use crate::kernel_timing::{Fixture, KernelSource, fingerprint};
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        for depth in [8, 10] {
            let (coeff_shift, mut rng) = (depth - 8, 0x2545_f491);
            let mut pad: [u16; CDEF_PADDED_AREA] =
                core::array::from_fn(|_| (lcg(&mut rng) >> (32 - depth)) as u16);
            let centered = core::array::from_fn(|y| {
                core::array::from_fn(|x| {
                    i32::from(pad[(y + 2) * CDEF_PADDED_SIDE + x + 2] >> coeff_shift) - 128
                })
            });
            let workload = format!("recon/cdef-direction/{depth}bit/8x8");
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":16,"width":8,"height":8,"stride":{CDEF_PADDED_SIDE},"origin":[2,2],"coeff_shift":{coeff_shift},"pixels_per_call":64}}"#
            );
            let input_fingerprint = fingerprint(pad.iter().flat_map(|&n| n.to_le_bytes()));
            macro_rules! register {
                ($token:ident, $kernel:ident, $name:literal, $kind:ident, $isa:expr) => {{
                    let isa = $isa;
                    checked_alias(
                        &format!("{workload}/{}", $name),
                        selected_route(backend, $name)
                            .then(|| format!("recon/cdef_direction/8x8/{depth}bit")),
                        &Fixture {
                            workload_id: &workload,
                            descriptor: &descriptor,
                            input_fingerprint,
                            requested_policy: policy.as_str(),
                            resolved_backend: resolved.name(),
                            implementation: &format!("cdef.direction.{}.{isa}", $name),
                            source: KernelSource::$kind(isa),
                            production_dispatch: false,
                        },
                        &mut pad,
                        |pad| {
                            $kernel(
                                $token,
                                cdef_direction_input::<_, CDEF_PADDED_SIDE, _>(
                                    $token,
                                    pad,
                                    coeff_shift,
                                ),
                            )
                        },
                        |_, got| assert_eq!(got, cdef_direction(&centered)),
                    );
                }};
            }
            with_direction_kernel!(backend, true, register);
        }
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_cdef_block() {
        time_cdef_block::<u8>(8);
        time_cdef_block::<u16>(10);
    }

    fn time_cdef_block<T: ReconSample>(depth: u8) {
        use crate::kernel_timing::{Fixture, KernelSource, fingerprint};
        const STRIDE: usize = 13;
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let (backend, shift) = (resolved.backend(), u32::from(depth - 8));
        let isa = backend.kind().as_str();
        for (boundary, width, height) in [(false, 8, 8), (true, 8, 8), (true, 5, 6)] {
            let mut rng = 0x2545_f491;
            let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|idx| {
                let (row, col) = (idx / CDEF_PADDED_SIDE, idx % CDEF_PADDED_SIDE);
                if boundary && (row < 2 || col < 2 || row >= height + 2 || col >= width + 2) {
                    CDEF_UNAVAILABLE
                } else {
                    (lcg(&mut rng) >> (32 - depth)) as u16
                }
            });
            let mode = if boundary { "boundary" } else { "interior" };
            for (pri, sec) in [(6, 2), (6, 0), (0, 2), (0, 0)] {
                let filter = CdefBlockFilter {
                    pri_str: pri << shift,
                    sec_str: sec << shift,
                    damping: 4 + shift as i32,
                    dir: 3,
                    coeff_shift: shift,
                };
                let label =
                    format!("recon/cdef-block/{depth}bit/{mode}/{width}x{height}/{pri}-{sec}");
                let desc = format!(
                    r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"width":{width},"height":{height},"output_stride":{STRIDE},"source_stride":{CDEF_PADDED_SIDE},"boundary":{boundary},"primary":{pri},"secondary":{sec},"direction":3,"damping":{},"guard":7,"pixels_per_call":{}}}"#,
                    8 * size_of::<T>(),
                    filter.damping,
                    width * height,
                );
                let guard = T::try_from_u16(7).unwrap();
                splot_core::with_simd!(backend, simd => checked_alias(
                    &label,
                    ((width, height, pri, sec) == (8, 8, 6, 2)).then(|| format!("recon/cdef_{mode}/8x8/{depth}bit")),
                    &Fixture {
                        workload_id: &label, descriptor: &desc,
                        input_fingerprint: fingerprint(pad.iter().flat_map(|&val| val.to_le_bytes())),
                        requested_policy: policy.as_str(), resolved_backend: resolved.name(),
                        implementation: &format!("cdef.block.{mode}.{isa}"),
                        source: if boundary && isa == "avx2" && (pri != 0 || sec != 0) {
                            KernelSource::NativeSimd(isa)
                        } else { KernelSource::generic(isa) },
                        production_dispatch: false,
                    },
                    &mut [guard; STRIDE * 8],
                    |out| if boundary {
                        cdef_filter_block_with::<_, true>(backend, &pad, (width, height), &filter, (out, STRIDE))
                    } else {
                        cdef_filter_block_with::<_, false>(backend, &pad, (width, height), &filter, (out, STRIDE))
                    },
                    |out, wrote| {
                        assert!(wrote);
                        assert!(out.iter().enumerate().all(|(idx, &got)| {
                            let (row, col) = (idx / STRIDE, idx % STRIDE);
                            i32::from(got.to_u16()) == if row < height && col < width { per_sample_reference(&pad, row, col, &filter) } else { 7 }
                        }));
                    },
                ));
            }
        }
    }

    fn per_sample_reference(
        pad: &[u16; CDEF_PADDED_AREA],
        row: usize,
        col: usize,
        filter: &CdefBlockFilter,
    ) -> i32 {
        reference_sample(filter, |dy, dx| {
            let value = pad[(row + 2).wrapping_add_signed(dy) * CDEF_PADDED_SIDE
                + (col + 2).wrapping_add_signed(dx)];
            CdefTap {
                value: i32::from(value),
                available: value != CDEF_UNAVAILABLE,
            }
        })
    }

    #[test]
    fn direction_constrain_and_tables_match_spec() {
        let backend = crate::test_backend();
        assert_eq!(cdef_direction(&[[0; 8]; 8]), (0, 0));
        assert_eq!(
            (
                CDEF_UV_DIR[1][1][7],
                CDEF_UV_DIR[0][1][1],
                CDEF_DIRECTIONS[0][0],
                CDEF_DIRECTIONS[7][1]
            ),
            (7, 2, [-1, 1], [2, -1])
        );
        let mk = |pri_str, sec_str, damping| CdefBlockFilter {
            pri_str,
            sec_str,
            damping,
            dir: 0,
            coeff_shift: 2,
        };
        assert_eq!(
            [
                cdef_window_mode(&mk(-4, 0, 6), 0),
                cdef_window_mode(&mk(0, -2, 6), 0),
                cdef_window_mode(&mk(4, 2, 200), 70_000),
                cdef_window_mode(&mk(4, 0, 200), 3),
            ],
            [CDEF_GENERAL, CDEF_GENERAL, CDEF_CLAMPED, CDEF_LINEAR],
        );
        for (thr, damp) in [(0, 4), (4, 4), (8, 5), (63, 8), (256, 8)] {
            let adj = constrain_damping_adj(thr, damp);
            for diff in [-300, -50, -6, 0, 6, 50, 300] {
                assert_eq!(
                    cdef_constrain(diff, thr, damp),
                    constrain_with_adj(diff, thr, adj)
                );
            }
        }
        let (mut state, mut dirs) = (0x2545_f491u32, [0usize; 8]);
        for case in 0..320usize {
            let slope = (case % 9) as i32 - 4;
            let block: [[i32; 8]; 8] = if case.is_multiple_of(11) {
                [[if case.is_multiple_of(2) { -128 } else { 127 }; 8]; 8]
            } else {
                core::array::from_fn(|row| {
                    core::array::from_fn(|col| {
                        let ramp = slope
                            * (row as i32 * (case % 3) as i32 + col as i32 * (case % 5) as i32);
                        (ramp * 6 + ((lcg(&mut state) >> 8) % 64) as i32 - 32).clamp(-128, 127)
                    })
                })
            };
            let exp = cdef_direction(&block);
            dirs[exp.0] += 1;
            let mut pad = [0u16; CDEF_PADDED_AREA];
            for (r, row) in block.iter().enumerate() {
                for (c, &val) in row.iter().enumerate() {
                    pad[(r + 2) * CDEF_PADDED_SIDE + c + 2] = (val + 128) as u16;
                }
            }
            assert_eq!(cdef_direction_padded_with(backend, &pad, 0), exp);
        }
        assert!(dirs.iter().all(|&count| count > 0));
        for shift in [0u32, 2, 4] {
            let (mut pad, mut block) = ([0u16; CDEF_PADDED_AREA], [[0i32; 8]; 8]);
            for (r, row) in block.iter_mut().enumerate() {
                for (c, slot) in row.iter_mut().enumerate() {
                    let sample = ((lcg(&mut state) >> 16) & ((256 << shift) - 1)) as u16;
                    pad[(r + 2) * CDEF_PADDED_SIDE + c + 2] = sample;
                    *slot = (i32::from(sample) >> shift) - 128;
                }
            }
            assert_eq!(
                cdef_direction_padded_with(backend, &pad, shift),
                cdef_direction(&block)
            );
        }
    }

    fn gathered_rows_match_plain_copy<T: ReconSample>() {
        const STRIDE: usize = 15;
        let backend = crate::test_backend();
        let samples: Vec<T> = (0..STRIDE * 13)
            .map(|idx| T::try_from_u16((idx * 37) as u16 & T::MAX_VALUE).unwrap())
            .collect();
        for (span, rows) in (0..=13).flat_map(|span| (1..=12).map(move |rows| (span, rows))) {
            for at in [0, 1, 2, 2 * CDEF_PADDED_SIDE + 1] {
                let (mut pad, valid) = ([7; CDEF_PADDED_AREA], (1..=12).contains(&span));
                let mut want = pad;
                for (row, col) in (0..rows).flat_map(|row| (0..span).map(move |col| (row, col))) {
                    if valid {
                        want[at + row * CDEF_PADDED_SIDE + col] =
                            samples[3 + row * STRIDE + col].to_u16();
                    }
                }
                let size = (span, rows);
                let mut gather = |samples: &[T]| {
                    cdef_gather_rows_with(backend, samples, STRIDE, &mut pad, (3, at), size)
                };
                assert_eq!(gather(&samples), valid);
                assert!(!gather(&samples[..2 + (rows - 1) * STRIDE + span]));
                assert_eq!(pad, want);
            }
        }
    }

    fn boundary_samples<T: ReconSample>(state: &mut u32, shift: u32, max: u16) {
        let backend = crate::test_backend();
        for (w, h) in [(8, 8), (1, 8), (5, 6), (7, 1)] {
            for pat in 0..4usize {
                let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|i| {
                    let (r, c) = (i / CDEF_PADDED_SIDE, i % CDEF_PADDED_SIDE);
                    let rnd = (lcg(state) >> 16) as u16 & max;
                    let v = [0, max, [0, max][i & 1], rnd][pat];
                    if r < 2 || c < 2 || r >= h + 2 || c >= w + 2 {
                        CDEF_UNAVAILABLE
                    } else {
                        v
                    }
                });
                for (pri, sec) in [(0, 0), (8, 0), (0, 4), (12, 4)] {
                    let flt = CdefBlockFilter {
                        pri_str: pri << shift,
                        sec_str: sec << shift,
                        damping: 5 + shift as i32,
                        dir: (w + h) & 7,
                        coeff_shift: shift,
                    };
                    let mut out = [T::try_from_u16(7).unwrap(); 80];
                    assert!(cdef_filter_block_boundary_to_valid_stride_with(
                        backend, &pad, w, h, &flt, &mut out, 10
                    ));
                    assert!(out.iter().enumerate().all(|(i, &v)| i32::from(v.to_u16())
                        == if i / 10 < h && i % 10 < w {
                            per_sample_reference(&pad, i / 10, i % 10, &flt)
                        } else {
                            7
                        }));
                }
            }
        }
    }

    #[test]
    fn block_boundary_pair_and_flat_match_oracle() {
        gathered_rows_match_plain_copy::<u8>();
        gathered_rows_match_plain_copy::<u16>();
        let (backend, mut state) = (crate::test_backend(), 0x1234_5678u32);
        let mk_flt = |pri_str, sec_str, damping, dir, coeff_shift| CdefBlockFilter {
            pri_str,
            sec_str,
            damping,
            dir,
            coeff_shift,
        };
        for (shift, max_s) in [(0u32, 255u32), (2, 1023), (4, 4095)] {
            for pat in 0..4usize {
                let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|idx| {
                    let rnd = ((lcg(&mut state) >> 16) % (max_s + 1)) as u16;
                    [0, max_s as u16, [0, max_s as u16][idx & 1], rnd][pat]
                });
                for dir in 0..8 {
                    for (pri, sec) in [(0, 0), (1, 0), (0, 2), (4, 2), (63, 63)] {
                        let flt = mk_flt(pri << shift, sec << shift, 4 + shift as i32, dir, shift);
                        for (w, h) in [(8, 8), (4, 4)] {
                            let (mut out, mut out8) = ([u16::MAX; 104], [7u8; 104]);
                            let ok16 = cdef_filter_block_interior_to_valid_stride_with(
                                backend, &pad, w, h, &flt, &mut out, 13,
                            );
                            let ok8 = shift != 0
                                || cdef_filter_block_interior_to_valid_stride_with(
                                    backend, &pad, w, h, &flt, &mut out8, 13,
                                );
                            assert!(ok16 && ok8);
                            assert!((0..h * w).all(|i| {
                                let want = per_sample_reference(&pad, i / w, i % w, &flt);
                                let at = (i / w) * 13 + i % w;
                                i32::from(out[at]) == want
                                    && (shift != 0 || i32::from(out8[at]) == want)
                            }));
                        }
                    }
                }
            }
        }
        boundary_samples::<u8>(&mut state, 0, 255);
        boundary_samples::<u16>(&mut state, 2, 1023);
        let mut luma_pad = [333u16; CDEF_PADDED_AREA];
        luma_pad[12 * CDEF_PADDED_SIDE] = 999;
        assert!(cdef_window_flat_with::<CDEF_PADDED_SIDE, 12, 12, 1>(
            backend, &luma_pad
        ));
        luma_pad[5 * CDEF_PADDED_SIDE + 11] = 334;
        assert!(!cdef_window_flat_with::<CDEF_PADDED_SIDE, 12, 12, 1>(
            backend, &luma_pad
        ));
        let mut pair_pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|i| [120, 880][i & 1]);
        assert!(cdef_window_flat_with::<CDEF_PAIR_STRIDE, 8, 16, 2>(
            backend, &pair_pad
        ));
        pair_pad[3 * CDEF_PAIR_STRIDE + 15] = 881;
        assert!(!cdef_window_flat_with::<CDEF_PAIR_STRIDE, 8, 16, 2>(
            backend, &pair_pad
        ));
    }
}
