// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 512-bit 2-row AVX-512 (`x86-64-v4`) GDF row-pair kernel.

use core::arch::x86_64::{
    __m256i, __m512i, __mmask32, _mm_cvtsi128_si32, _mm_max_epu16, _mm_min_epu16, _mm_minpos_epu16,
    _mm_set1_epi16, _mm_xor_si128, _mm256_abs_epi32, _mm256_add_epi32, _mm256_castsi256_si128,
    _mm256_cmpgt_epi32_mask, _mm256_extracti128_si256, _mm256_max_epu16, _mm256_min_epu16,
    _mm256_set1_epi32, _mm256_setzero_si256, _mm256_srai_epi32, _mm512_abs_epi16, _mm512_add_epi16,
    _mm512_adds_epu16, _mm512_broadcast_i64x4, _mm512_castsi256_si512, _mm512_castsi512_si256,
    _mm512_cmpgt_epi16_mask, _mm512_extracti64x4_epi64, _mm512_inserti64x4, _mm512_madd_epi16,
    _mm512_mask_mov_epi16, _mm512_mask_sub_epi16, _mm512_max_epi16, _mm512_max_epu16,
    _mm512_min_epi16, _mm512_min_epu16, _mm512_movepi16_mask, _mm512_mulhrs_epi16,
    _mm512_mullo_epi16, _mm512_packs_epi32, _mm512_set1_epi16, _mm512_set1_epi32,
    _mm512_setzero_si512, _mm512_slli_epi32, _mm512_srai_epi32, _mm512_sub_epi16, _mm512_sub_epi32,
    _mm512_unpackhi_epi16, _mm512_unpackhi_epi32, _mm512_unpacklo_epi16, _mm512_unpacklo_epi32,
};

use super::inlane::{ABOVE_OFFSET, BELOW_OFFSET, COMB_OFFSET, PRODUCTS};
use super::{GDF_COORDS, GdfSymParams, ROUGH, TAP_COLUMN_REACH, TAP_REACH, TILE_SPAN, TILE_STRIDE};
use crate::avx512_v4;

type Sums = [[__m512i; 2]; 3];

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_rows(w: &[u16; TILE_SPAN], r0: usize, r1: usize, col: usize) -> __m512i {
    let o0 = r0 * TILE_STRIDE + col;
    let o1 = r1 * TILE_STRIDE + col;
    let r0 = match w.get(o0..).and_then(|s| s.first_chunk::<16>()) {
        Some(c) => avx512_v4::load_u16x16(c),
        None => _mm256_setzero_si256(),
    };
    let r1 = match w.get(o1..).and_then(|s| s.first_chunk::<16>()) {
        Some(c) => avx512_v4::load_u16x16(c),
        None => _mm256_setzero_si256(),
    };
    _mm512_inserti64x4(_mm512_castsi256_si512(r0), r1, 1)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reduce_range(low: __m512i, high: __m512i) -> u16 {
    let lo256 = _mm256_min_epu16(
        _mm512_castsi512_si256(low),
        _mm512_extracti64x4_epi64::<1>(low),
    );
    let hi256 = _mm256_max_epu16(
        _mm512_castsi512_si256(high),
        _mm512_extracti64x4_epi64::<1>(high),
    );
    let lo128 = _mm_min_epu16(
        _mm256_castsi256_si128(lo256),
        _mm256_extracti128_si256::<1>(lo256),
    );
    let hi128 = _mm_max_epu16(
        _mm256_castsi256_si128(hi256),
        _mm256_extracti128_si256::<1>(hi256),
    );
    let min_v = _mm_cvtsi128_si32(_mm_minpos_epu16(lo128)) as u16;
    let inv = _mm_cvtsi128_si32(_mm_minpos_epu16(_mm_xor_si128(hi128, _mm_set1_epi16(-1)))) as u16;
    (!inv).wrapping_sub(min_v)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn window_range_v4(w: &[u16; TILE_SPAN], limit: u16) -> u16 {
    let (mut low, mut high) = (_mm512_set1_epi16(-1), _mm512_setzero_si512());
    macro_rules! pair_rows {
        ($($r0:literal $r1:literal;)*) => {$({
            const REACH: usize = {
                let r: usize = $r0;
                let (above, below) = (r.abs_diff(TAP_REACH), r.abs_diff(TAP_REACH + 1));
                TAP_COLUMN_REACH[if above < below { above } else { below }]
            };
            if REACH == 0 {
                let s = load_rows(w, $r0, $r1, TAP_REACH);
                low = _mm512_min_epu16(low, s);
                high = _mm512_max_epu16(high, s);
            } else {
                let s0 = load_rows(w, $r0, $r1, TAP_REACH - REACH);
                let s1 = load_rows(w, $r0, $r1, TAP_REACH + REACH);
                low = _mm512_min_epu16(low, _mm512_min_epu16(s0, s1));
                high = _mm512_max_epu16(high, _mm512_max_epu16(s0, s1));
            }
        })*};
    }
    pair_rows!(6 7;);
    if reduce_range(low, high) > limit {
        return ROUGH;
    }
    pair_rows!(0 13; 1 12; 2 11; 3 10; 4 9; 5 8;);
    let r = reduce_range(low, high);
    if r > limit { ROUGH } else { r }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn swap(a: __m512i, b: __m512i, mask: __mmask32) -> (__m512i, __m512i) {
    (
        _mm512_mask_mov_epi16(a, mask, b),
        _mm512_mask_mov_epi16(b, mask, a),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn tap_diffs<const TAP: usize>(
    w: &[u16; TILE_SPAN],
    (above, below): (__m512i, __m512i),
) -> (__m512i, __m512i) {
    let dy = GDF_COORDS[TAP].0 as usize;
    let dx_l = (TAP_REACH as isize - GDF_COORDS[TAP].1) as usize;
    let dx_r = (TAP_REACH as isize + GDF_COORDS[TAP].1) as usize;
    (
        _mm512_sub_epi16(
            above,
            load_rows(w, TAP_REACH - dy, TAP_REACH + 1 - dy, dx_l),
        ),
        _mm512_sub_epi16(
            below,
            load_rows(w, TAP_REACH + dy, TAP_REACH + 1 + dy, dx_r),
        ),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn linear_comb<const TAP: usize>(w: &[u16; TILE_SPAN], center2: __m512i) -> __m512i {
    let dy = GDF_COORDS[TAP].0 as usize;
    let dx_l = (TAP_REACH as isize - GDF_COORDS[TAP].1) as usize;
    let dx_r = (TAP_REACH as isize + GDF_COORDS[TAP].1) as usize;
    let t = load_rows(w, TAP_REACH - dy, TAP_REACH + 1 - dy, dx_l);
    let b = load_rows(w, TAP_REACH + dy, TAP_REACH + 1 + dy, dx_r);
    _mm512_sub_epi16(center2, _mm512_add_epi16(t, b))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clipped_sum(above: __m512i, below: __m512i, bounds: &[[u16; 16]; 4]) -> __m512i {
    let b = |i: usize| _mm512_set1_epi16(bounds[i][0] as i16);
    let a = _mm512_min_epu16(_mm512_max_epu16(above, b(0)), b(1));
    let c = _mm512_min_epu16(_mm512_max_epu16(below, b(2)), b(3));
    _mm512_max_epu16(
        _mm512_adds_epu16(a, c),
        _mm512_set1_epi16((COMB_OFFSET - 511) as i16),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add<const SLOT: usize>(sums: &mut Sums, a: __m512i, b: __m512i, params: &GdfSymParams) {
    let pair = [_mm512_unpacklo_epi16(a, b), _mm512_unpackhi_epi16(a, b)];
    macro_rules! add_pairs {
        ($($p:literal)*) => {$(if PRODUCTS[$p].0 == SLOT {
            let pw = &params.slot.pair_weights[$p];
            let w32 = u32::from(pw[0] as u16) | (u32::from(pw[1] as u16) << 16);
            let w = _mm512_set1_epi32(w32 as i32);
            let sum = &mut sums[PRODUCTS[$p].1];
            for (s, half) in sum.iter_mut().zip(pair) {
                *s = _mm512_sub_epi32(*s, _mm512_madd_epi16(half, w));
            }
        })*};
    }
    add_pairs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14);
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn packed_digits(low: __m512i, high: __m512i, scale: i16) -> __m512i {
    let zero = _mm512_setzero_si512();
    let value = _mm512_max_epi16(_mm512_packs_epi32(low, high), _mm512_set1_epi16(-32767));
    let mag = _mm512_mulhrs_epi16(_mm512_abs_epi16(value), _mm512_set1_epi16(scale));
    let neg = _mm512_cmpgt_epi16_mask(zero, value);
    let signed = _mm512_mask_sub_epi16(mag, neg, zero, mag);
    _mm512_min_epi16(signed, _mm512_set1_epi16(scale - 1))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn error_index(sums: &Sums, params: &GdfSymParams) -> [u16; 32] {
    let [first, second, third] = sums.map(|[lo, hi]| packed_digits(lo, hi, params.scale));
    let slot = &params.slot;
    let idx = _mm512_add_epi16(
        _mm512_add_epi16(
            _mm512_mullo_epi16(first, _mm512_set1_epi16(slot.index_radix_sq)),
            _mm512_mullo_epi16(second, _mm512_set1_epi16(slot.index_radix)),
        ),
        _mm512_add_epi16(third, _mm512_set1_epi16(slot.index_offset)),
    );
    let mut out = [0u16; 32];
    avx512_v4::store_u16x32(&mut out, idx);
    out
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_pairs_v4<const LINEAR_ONLY: bool>(
    window: &[u16; TILE_SPAN],
    (transposed, mirrored): (__mmask32, __mmask32),
    gradient: [__m512i; 2],
    clipped: u32,
    params: &GdfSymParams,
) -> [u16; 32] {
    let center = load_rows(window, TAP_REACH, TAP_REACH + 1, TAP_REACH);
    let centers = (
        _mm512_add_epi16(center, _mm512_set1_epi16(ABOVE_OFFSET as i16)),
        _mm512_add_epi16(center, _mm512_set1_epi16(BELOW_OFFSET as i16)),
    );
    let center2 = _mm512_add_epi16(centers.0, centers.1);
    let bias = &params.slot.tap_bias;
    let mut sums: Sums = [
        [_mm512_set1_epi32(bias[0]); 2],
        [_mm512_set1_epi32(bias[1]); 2],
        gradient,
    ];
    macro_rules! pair {
        ($u:literal, $k:literal, $t:literal, $mask:expr) => {
            if LINEAR_ONLY || clipped & (1 << $u) == 0 {
                let (lo, hi) = swap(
                    linear_comb::<$k>(window, center2),
                    linear_comb::<$t>(window, center2),
                    $mask,
                );
                [lo, hi]
            } else {
                let (ka, kb) = tap_diffs::<$k>(window, centers);
                let (ta, tb) = tap_diffs::<$t>(window, centers);
                let (ka, ta) = swap(ka, ta, $mask);
                let (kb, tb) = swap(kb, tb, $mask);
                [
                    clipped_sum(ka, kb, &params.slot.bounds[$k]),
                    clipped_sum(ta, tb, &params.slot.bounds[$t]),
                ]
            }
        };
    }
    let [t4, t6, t7, t11] = if LINEAR_ONLY || clipped & 1 == 0 {
        let (ab0, ab1) = swap(
            linear_comb::<4>(window, center2),
            linear_comb::<6>(window, center2),
            mirrored,
        );
        let (cd0, cd1) = swap(
            linear_comb::<7>(window, center2),
            linear_comb::<11>(window, center2),
            mirrored,
        );
        let ((first, third), (second, fourth)) =
            (swap(ab0, cd0, transposed), swap(ab1, cd1, transposed));
        [first, second, third, fourth]
    } else {
        let (t4_hi, t4_lo) = tap_diffs::<4>(window, centers);
        let (t6_hi, t6_lo) = tap_diffs::<6>(window, centers);
        let (t7_hi, t7_lo) = tap_diffs::<7>(window, centers);
        let (t11_hi, t11_lo) = tap_diffs::<11>(window, centers);
        let (ab0, ab1) = swap(t4_hi, t6_hi, mirrored);
        let (cd0, cd1) = swap(t7_hi, t11_hi, mirrored);
        let ((a0, a2), (a1, a3)) = (swap(ab0, cd0, transposed), swap(ab1, cd1, transposed));
        let (bb0, bb1) = swap(t4_lo, t6_lo, mirrored);
        let (db0, db1) = swap(t7_lo, t11_lo, mirrored);
        let ((b0, b2), (b1, b3)) = (swap(bb0, db0, transposed), swap(bb1, db1, transposed));
        [
            clipped_sum(a0, b0, &params.slot.bounds[4]),
            clipped_sum(a1, b1, &params.slot.bounds[6]),
            clipped_sum(a2, b2, &params.slot.bounds[7]),
            clipped_sum(a3, b3, &params.slot.bounds[11]),
        ]
    };
    add::<5>(&mut sums, t4, t6, params);
    add::<6>(&mut sums, t7, t11, params);
    let [t0, t12] = pair!(1, 0, 12, transposed);
    let [t1, t13] = pair!(1, 1, 13, transposed);
    add::<0>(&mut sums, t0, t1, params);
    add::<1>(&mut sums, t12, t13, params);
    let [t2, t14] = pair!(2, 2, 14, transposed);
    let [t3, t15] = pair!(2, 3, 15, transposed);
    add::<2>(&mut sums, t2, t3, params);
    add::<3>(&mut sums, t14, t15, params);
    add::<4>(&mut sums, t3, t15, params);
    let [t8, t10] = pair!(3, 8, 10, mirrored);
    add::<7>(&mut sums, t8, t10, params);
    let [t9, t17] = pair!(4, 9, 17, transposed);
    add::<8>(&mut sums, t9, t17, params);
    let [t5, t16] = pair!(5, 5, 16, transposed);
    add::<9>(&mut sums, t5, t16, params);
    error_index(&sums, params)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn unpack_blocks(g256: __m256i) -> [__m512i; 2] {
    let g = _mm512_broadcast_i64x4(g256);
    [_mm512_unpacklo_epi32(g, g), _mm512_unpackhi_epi32(g, g)]
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn gdf_slot_rows_v4(
    w: &[u16; TILE_SPAN],
    [out0, out1]: [&mut [i8; 16]; 2],
    table: &[i8; 1 << 16],
    classes: [i32; 8],
    params: &GdfSymParams,
) {
    let range = window_range_v4(w, params.slot.mixed_bound);
    let c256 = avx512_v4::load_i32x8(&classes);
    let grad = _mm256_srai_epi32(c256, 2);
    if i32::from(range) <= params.zero_range
        && _mm256_cmpgt_epi32_mask(
            _mm256_abs_epi32(grad),
            _mm256_set1_epi32(params.zero_gradient),
        ) == 0
    {
        (*out0, *out1) = ([0; 16], [0; 16]);
        return;
    }
    if range == 0 {
        let init: Sums = [
            [_mm512_set1_epi32(params.bias[0]); 2],
            [_mm512_set1_epi32(params.bias[1]); 2],
            unpack_blocks(_mm256_add_epi32(grad, _mm256_set1_epi32(params.bias[2]))),
        ];
        let pos = error_index(&init, params);
        for (dst, &p) in out0.iter_mut().zip(&pos[..16]) {
            *dst = table[usize::from(p)];
        }
        *out1 = *out0;
        return;
    }
    let c512 = _mm512_broadcast_i64x4(c256);
    let transposed = _mm512_movepi16_mask(_mm512_srai_epi32(_mm512_slli_epi32(c512, 31), 31));
    let mirrored = _mm512_movepi16_mask(_mm512_srai_epi32(_mm512_slli_epi32(c512, 30), 31));
    let gradient = unpack_blocks(_mm256_add_epi32(
        grad,
        _mm256_set1_epi32(params.slot.tap_bias[2]),
    ));
    let pos = if range <= params.slot.linear_bound {
        row_pairs_v4::<true>(w, (transposed, mirrored), gradient, 0, params)
    } else {
        let clipped = if range == ROUGH {
            u32::MAX
        } else {
            params.slot.mixed_units
        };
        row_pairs_v4::<false>(w, (transposed, mirrored), gradient, clipped, params)
    };
    for (dst, &p) in out0.iter_mut().zip(&pos[..16]) {
        *dst = table[usize::from(p)];
    }
    for (dst, &p) in out1.iter_mut().zip(&pos[16..]) {
        *dst = table[usize::from(p)];
    }
}
