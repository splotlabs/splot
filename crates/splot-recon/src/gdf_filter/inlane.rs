// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! x86 AVX2 GDF row-pair kernel: class-0 slots with per-class tap swaps and `pmaddwd`.

use fearless_simd::{Avx2, Simd, i16x16, i32x8, kernel, prelude::*, u16x16};
use splot_core::tables::loop_restoration::{GDF_ALPHA, GDF_BIAS, GDF_WEIGHT};

use super::{
    ErrorRows, GDF_COORDS, GdfRunConfig, GdfSymParams, LINEAR_RANGE, ROUGH, RowPairs, TAP_GROUPS,
    TAP_REACH, TiledWindow, window_range,
};

#[repr(C, align(32))]
pub(super) struct SlotParams {
    bounds: [[[u16; 16]; 4]; GDF_COORDS.len()],
    pair_weights: [[i16; 16]; SYM_PAIRS.len()],
    linear_bound: u16,
    mixed_bound: u16,
    mixed_groups: u32,
    tap_bias: [i32; 3],
    index_radix: i16,
    index_radix_sq: i16,
    index_offset: i16,
}

const _: () = {
    use core::mem::{align_of, offset_of};
    assert!(align_of::<GdfSymParams>() >= 32);
    assert!(offset_of!(GdfSymParams, slot).is_multiple_of(32));
    assert!(offset_of!(SlotParams, bounds).is_multiple_of(32));
    assert!(offset_of!(SlotParams, pair_weights).is_multiple_of(32));
};

impl SlotParams {
    pub(super) fn new(block: &GdfRunConfig, scale: i16) -> Self {
        let alpha = &GDF_ALPHA[block.ref_dst_idx][block.qp_idx];
        let table = &GDF_WEIGHT[block.ref_dst_idx][block.qp_idx];
        let bias = GDF_BIAS[block.ref_dst_idx][block.qp_idx];
        let radix = 2 * scale;
        let mut weight_sums = [0i32; 3];
        let pair_weights = SYM_PAIRS.map(|(a, b, sum)| {
            let pair = [table[sum][a][0], table[sum][b][0]];
            weight_sums[sum] += i32::from(pair[0]) + i32::from(pair[1]);
            core::array::from_fn(|lane| pair[lane & 1])
        });
        let mixed_bound = UNITS
            .iter()
            .map(|unit| unit_bound(alpha, unit))
            .filter(|&bound| {
                UNITS
                    .iter()
                    .filter(|unit| unit_bound(alpha, unit) >= bound)
                    .map(|unit| unit_pairs(unit))
                    .sum::<usize>()
                    >= MIXED_PAIRS
            })
            .fold(0, u16::max)
            .min(LINEAR_RANGE);
        Self {
            linear_bound: UNITS.iter().fold(LINEAR_RANGE, |bound, unit| {
                bound.min(unit_bound(alpha, unit))
            }),
            mixed_bound,
            mixed_groups: UNITS
                .iter()
                .filter(|unit| unit_bound(alpha, unit) < mixed_bound)
                .fold(0, |groups, unit| groups | unit_groups(unit)),
            index_radix: radix,
            index_radix_sq: radix * radix,
            index_offset: (scale * radix + scale) * radix + scale,
            bounds: core::array::from_fn(|k| {
                let a = alpha[k][0];
                [
                    [ABOVE_OFFSET - a; 16],
                    [ABOVE_OFFSET + a; 16],
                    [BELOW_OFFSET - a; 16],
                    [BELOW_OFFSET + a; 16],
                ]
            }),
            pair_weights,
            tap_bias: core::array::from_fn(|sum| bias[sum] - COMB_BIAS * weight_sums[sum]),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct InLane;

impl RowPairs<Avx2> for InLane {
    #[cfg(test)]
    fn registration(
        self,
        _: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>) {
        (
            "gdf.inlane.avx2".into(),
            crate::kernel_timing::KernelSource::NativeSimd("avx2"),
        )
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn rows(
        self,
        simd: Avx2,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<Avx2>,
        (block, params): (&GdfRunConfig, &GdfSymParams),
    ) {
        slot_rows_with(simd, window, sink, classes, block, params);
    }
}

const SYM_PAIRS: [(usize, usize, usize); 15] = [
    (0, 1, 0),
    (12, 13, 1),
    (2, 3, 0),
    (14, 15, 1),
    (3, 15, 2),
    (4, 6, 0),
    (7, 11, 1),
    (8, 10, 0),
    (8, 10, 1),
    (9, 17, 0),
    (9, 17, 1),
    (9, 17, 2),
    (5, 16, 0),
    (5, 16, 1),
    (5, 16, 2),
];

const COMB_PAIRS: [(usize, usize); 10] = [
    (0, 1),
    (12, 13),
    (2, 3),
    (14, 15),
    (3, 15),
    (4, 6),
    (7, 11),
    (8, 10),
    (9, 17),
    (5, 16),
];

const PAIR_SLOT: [usize; SYM_PAIRS.len()] = {
    let mut slots = [0; SYM_PAIRS.len()];
    let mut pair = 0;
    while pair < SYM_PAIRS.len() {
        let mut slot = 0;
        while COMB_PAIRS[slot].0 != SYM_PAIRS[pair].0 || COMB_PAIRS[slot].1 != SYM_PAIRS[pair].1 {
            slot += 1;
        }
        slots[pair] = slot;
        pair += 1;
    }
    slots
};

#[inline(always)]
fn accumulate(
    simd: Avx2,
    sums: &mut Sums,
    (slot, pair, negated): (usize, [i16x16<Avx2>; 2], bool),
    params: &GdfSymParams,
) {
    macro_rules! add_pairs {
        ($($pair:literal)*) => {$(if PAIR_SLOT[$pair] == slot {
            const PAIR: usize = $pair;
            let weights = i16x16::from_slice(simd, &params.slot.pair_weights[PAIR]);
            let sum = &mut sums[SYM_PAIRS[PAIR].2];
            for (sum, half) in sum.iter_mut().zip(pair) {
                let product = simd.pairwise_dot_product_i16x16(half, weights);
                *sum = if negated { *sum - product } else { *sum + product };
            }
        })*};
    }
    add_pairs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14);
}

#[inline]
fn add<const SLOT: usize>(
    simd: Avx2,
    sums: &mut Sums,
    (linear, a, b): (bool, i16x16<Avx2>, i16x16<Avx2>),
    params: &GdfSymParams,
) {
    splot_core::in_scope!(simd, {
        let pair = unpack_pairs(simd, a, b);
        accumulate(simd, sums, (SLOT, pair, !linear), params);
    });
}

kernel!(
    #[inline(always)]
    fn unpack_pairs(t: Avx2, a: i16x16<Avx2>, b: i16x16<Avx2>) -> [i16x16<Avx2>; 2] {
        use core::arch::x86_64::{_mm256_unpackhi_epi16, _mm256_unpacklo_epi16};
        [
            _mm256_unpacklo_epi16(a.into(), b.into()).simd_into(t),
            _mm256_unpackhi_epi16(a.into(), b.into()).simd_into(t),
        ]
    }
);

kernel!(
    #[inline(always)]
    fn packed_digits(t: Avx2, low: i32x8<Avx2>, high: i32x8<Avx2>, scale: i16) -> i16x16<Avx2> {
        use core::arch::x86_64::{
            _mm256_min_epi16, _mm256_mulhrs_epi16, _mm256_packs_epi32, _mm256_set1_epi16,
            _mm256_sign_epi16,
        };
        let value = _mm256_packs_epi32(low.into(), high.into());
        let signed_scale = _mm256_sign_epi16(_mm256_set1_epi16(scale), value);
        let magnitude = _mm256_mulhrs_epi16(signed_scale, value);
        let signed = _mm256_sign_epi16(magnitude, value);
        _mm256_min_epi16(signed, _mm256_set1_epi16(scale - 1)).simd_into(t)
    }
);

kernel!(
    #[inline(always)]
    fn lane_range(_t: Avx2, low: u16x16<Avx2>, high: u16x16<Avx2>) -> u16 {
        use core::arch::x86_64::{
            _mm_cvtsi128_si32, _mm_max_epu16, _mm_min_epu16, _mm_minpos_epu16, _mm_set1_epi8,
            _mm_xor_si128, _mm256_castsi256_si128, _mm256_extracti128_si256,
        };
        let (low, high) = (low.into(), high.into());
        let low = _mm_min_epu16(
            _mm256_castsi256_si128(low),
            _mm256_extracti128_si256::<1>(low),
        );
        let high = _mm_max_epu16(
            _mm256_castsi256_si128(high),
            _mm256_extracti128_si256::<1>(high),
        );
        let inverted_max = _mm_minpos_epu16(_mm_xor_si128(high, _mm_set1_epi8(-1)));
        let min = _mm_cvtsi128_si32(_mm_minpos_epu16(low)) as u16;
        !(_mm_cvtsi128_si32(inverted_max) as u16) - min
    }
);

kernel!(
    #[inline(always)]
    fn unpack_blocks(t: Avx2, blocks: i32x8<Avx2>) -> [i32x8<Avx2>; 2] {
        use core::arch::x86_64::{_mm256_unpackhi_epi32, _mm256_unpacklo_epi32};
        let blocks = blocks.into();
        [
            _mm256_unpacklo_epi32(blocks, blocks).simd_into(t),
            _mm256_unpackhi_epi32(blocks, blocks).simd_into(t),
        ]
    }
);

const ABOVE_OFFSET: u16 = 32512;
const BELOW_OFFSET: u16 = COMB_OFFSET - ABOVE_OFFSET;
const COMB_OFFSET: u16 = u16::MAX - 512;
const COMB_BIAS: i32 = 65536 - COMB_OFFSET as i32;

type Centers<S> = (u16x16<S>, u16x16<S>);
type Sums = [[i32x8<Avx2>; 2]; 3];

#[expect(clippy::inline_always)]
#[inline(always)]
fn samples<S: Simd>(simd: S, row: &[u16; 28], col: usize) -> u16x16<S> {
    u16x16::from_slice(simd, &row[col..col + 16])
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn tap_diffs<S: Simd, const TAP: usize, const ROW: usize>(
    simd: S,
    window: &TiledWindow<'_>,
    (above, below): Centers<S>,
) -> (u16x16<S>, u16x16<S>) {
    let (dy, dx) = GDF_COORDS[TAP];
    let row = TAP_REACH + ROW;
    (
        above
            - samples(
                simd,
                window.row(row - dy as usize),
                (TAP_REACH as isize - dx) as usize,
            ),
        below
            - samples(
                simd,
                window.row(row + dy as usize),
                (TAP_REACH as isize + dx) as usize,
            ),
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn clipped_sum<S: Simd>(
    simd: S,
    above: u16x16<S>,
    below: u16x16<S>,
    bounds: &[[u16; 16]; 4],
) -> i16x16<S> {
    let bound = |index: usize| u16x16::from_slice(simd, &bounds[index]);
    let (above, below) = (
        above.max(bound(0)).min(bound(1)),
        below.max(bound(2)).min(bound(3)),
    );
    above
        .saturating_add(below)
        .max(u16x16::splat(simd, COMB_OFFSET - 511))
        .bitcast()
}

/// Exchange the selected lanes. Three-input blends cost several times a logic operation
/// on current cores, so the pair shares one masked difference.
#[expect(clippy::inline_always)]
#[inline(always)]
fn swap<S: Simd>(a: u16x16<S>, b: u16x16<S>, select: u16x16<S>) -> (u16x16<S>, u16x16<S>) {
    let exchanged = (a ^ b) & select;
    (a ^ exchanged, b ^ exchanged)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn linear_comb<S: Simd, const TAP: usize, const ROW: usize>(
    simd: S,
    window: &TiledWindow<'_>,
    center2: u16x16<S>,
) -> u16x16<S> {
    let (dy, dx) = GDF_COORDS[TAP];
    let row = TAP_REACH + ROW;
    samples(
        simd,
        window.row(row - dy as usize),
        (TAP_REACH as isize - dx) as usize,
    ) + samples(
        simd,
        window.row(row + dy as usize),
        (TAP_REACH as isize + dx) as usize,
    ) - center2
}

const T_NONE: u8 = 0;
const T_ALL: u8 = 1;
const T_MIXED: u8 = 2;

type Masks<S> = [u16x16<S>; 2];
#[expect(clippy::inline_always)]
#[inline(always)]
fn paired_combs<S: Simd, const K: usize, const T: usize, const ROW: usize, const SWAP: u8>(
    simd: S,
    window: &TiledWindow<'_>,
    centers: Centers<S>,
    select: u16x16<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 2] {
    let (above, below) = tap_diffs::<S, K, ROW>(simd, window, centers);
    let (t_above, t_below) = tap_diffs::<S, T, ROW>(simd, window, centers);
    let (above, t_above) = match SWAP {
        T_NONE => (above, t_above),
        T_ALL => (t_above, above),
        _ => swap(above, t_above, select),
    };
    let (below, t_below) = match SWAP {
        T_NONE => (below, t_below),
        T_ALL => (t_below, below),
        _ => swap(below, t_below, select),
    };
    [
        clipped_sum(simd, above, below, &params.slot.bounds[K]),
        clipped_sum(simd, t_above, t_below, &params.slot.bounds[T]),
    ]
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn cycle_combs<
    S: Simd,
    const A: usize,
    const B: usize,
    const C: usize,
    const D: usize,
    const ROW: usize,
    const TRANSPOSE: u8,
>(
    simd: S,
    window: &TiledWindow<'_>,
    centers: Centers<S>,
    [transposed, mirrored]: Masks<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 4] {
    let (a_above, a_below) = tap_diffs::<S, A, ROW>(simd, window, centers);
    let (b_above, b_below) = tap_diffs::<S, B, ROW>(simd, window, centers);
    let (c_above, c_below) = tap_diffs::<S, C, ROW>(simd, window, centers);
    let (d_above, d_below) = tap_diffs::<S, D, ROW>(simd, window, centers);
    let select4 = {
        #[inline(always)]
        |a: u16x16<S>, b: u16x16<S>, c: u16x16<S>, d: u16x16<S>| {
            let ((ab0, ab1), (cd0, cd1)) = (swap(a, b, mirrored), swap(c, d, mirrored));
            match TRANSPOSE {
                T_NONE => [ab0, ab1, cd0, cd1],
                T_ALL => [cd0, cd1, ab0, ab1],
                _ => {
                    let ((first, third), (second, fourth)) =
                        (swap(ab0, cd0, transposed), swap(ab1, cd1, transposed));
                    [first, second, third, fourth]
                }
            }
        }
    };
    let above = select4(a_above, b_above, c_above, d_above);
    let below = select4(a_below, b_below, c_below, d_below);
    [
        clipped_sum(simd, above[0], below[0], &params.slot.bounds[A]),
        clipped_sum(simd, above[1], below[1], &params.slot.bounds[B]),
        clipped_sum(simd, above[2], below[2], &params.slot.bounds[C]),
        clipped_sum(simd, above[3], below[3], &params.slot.bounds[D]),
    ]
}

const LINEAR: u8 = 0;
const MIXED: u8 = 1;
const CLIPPED: u8 = 2;

const UNITS: [&[usize]; 6] = [&[4], &[0, 1], &[2, 3], &[8], &[9], &[5]];
const MIXED_PAIRS: usize = 6;

const fn unit_pairs(unit: &[usize]) -> usize {
    let (mut pairs, mut index) = (0, 0);
    while index < unit.len() {
        pairs += TAP_GROUPS[tap_group(unit[index])].len() / 2;
        index += 1;
    }
    pairs
}

fn unit_bound(alpha: &[[u16; 4]], unit: &[usize]) -> u16 {
    unit.iter()
        .flat_map(|&tap| TAP_GROUPS[tap_group(tap)])
        .fold(u16::MAX, |bound, &k| bound.min(alpha[k][0]))
}

const fn unit_groups(unit: &[usize]) -> u32 {
    let (mut groups, mut index) = (0, 0);
    while index < unit.len() {
        groups |= 1 << tap_group(unit[index]);
        index += 1;
    }
    groups
}

const fn tap_group(k: usize) -> usize {
    let mut group = 0;
    loop {
        let mut index = 0;
        while index < TAP_GROUPS[group].len() {
            if TAP_GROUPS[group][index] == k {
                return group;
            }
            index += 1;
        }
        group += 1;
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn error_index(simd: Avx2, sums: Sums, params: &GdfSymParams) -> [u16; 16] {
    let scale = params.scale;
    let [first, second, third] = sums.map(|[low, high]| packed_digits(simd, low, high, scale));
    let slot = &params.slot;
    (first * slot.index_radix_sq + second * slot.index_radix + third + slot.index_offset)
        .bitcast::<u16x16<Avx2>>()
        .to_array()
}

#[inline(never)]
fn row_index<const ROW: usize, const TIER: u8, const TRANSPOSE: u8>(
    simd: Avx2,
    window: &TiledWindow<'_>,
    masks: &Masks<Avx2>,
    gradient: &[i32x8<Avx2>; 2],
    clipped: u32,
    params: &GdfSymParams,
) -> [u16; 16] {
    splot_core::in_scope!(simd, {
        let center = samples(simd, window.row(TAP_REACH + ROW), TAP_REACH);
        let centers = (center + ABOVE_OFFSET, center + BELOW_OFFSET);
        let center2 = centers.0 + centers.1;
        let [transposed, mirrored] = *masks;
        macro_rules! unit {
            ($unit:literal, |$linear:ident| $body:block) => {{
                const GROUPS: u32 = unit_groups(UNITS[$unit]);
                if TIER == LINEAR || (TIER == MIXED && clipped & GROUPS == 0) {
                    let $linear = true;
                    $body
                } else {
                    let $linear = false;
                    $body
                }
            }};
        }
        macro_rules! pair {
            ($linear:ident, $k:literal, $t:literal, $select:expr, $swap:expr) => {
                if $linear {
                    let k = linear_comb::<Avx2, $k, ROW>(simd, window, center2);
                    let t = linear_comb::<Avx2, $t, ROW>(simd, window, center2);
                    let (k, t) = match $swap {
                        T_NONE => (k, t),
                        T_ALL => (t, k),
                        _ => swap(k, t, $select),
                    };
                    [k.bitcast(), t.bitcast()]
                } else {
                    paired_combs::<Avx2, $k, $t, ROW, $swap>(simd, window, centers, $select, params)
                }
            };
        }
        let bias = &params.slot.tap_bias;
        let mut sums = [
            [i32x8::splat(simd, bias[0]); 2],
            [i32x8::splat(simd, bias[1]); 2],
            *gradient,
        ];
        unit!(0, |linear| {
            let [tap4, tap6, tap7, tap11] = if linear {
                let comb = {
                    #[inline(always)]
                    |tap: u16x16<Avx2>| tap.bitcast::<i16x16<Avx2>>()
                };
                let (a, b) = swap(
                    linear_comb::<Avx2, 4, ROW>(simd, window, center2),
                    linear_comb::<Avx2, 6, ROW>(simd, window, center2),
                    mirrored,
                );
                let (c, d) = swap(
                    linear_comb::<Avx2, 7, ROW>(simd, window, center2),
                    linear_comb::<Avx2, 11, ROW>(simd, window, center2),
                    mirrored,
                );
                let ((first, third), (second, fourth)) = match TRANSPOSE {
                    T_NONE => ((a, c), (b, d)),
                    T_ALL => ((c, a), (d, b)),
                    _ => (swap(a, c, transposed), swap(b, d, transposed)),
                };
                [comb(first), comb(second), comb(third), comb(fourth)]
            } else {
                cycle_combs::<Avx2, 4, 6, 7, 11, ROW, TRANSPOSE>(
                    simd, window, centers, *masks, params,
                )
            };
            add::<5>(simd, &mut sums, (linear, tap4, tap6), params);
            add::<6>(simd, &mut sums, (linear, tap7, tap11), params);
        });
        unit!(1, |linear| {
            let [tap0, tap12] = pair!(linear, 0, 12, transposed, TRANSPOSE);
            let [tap1, tap13] = pair!(linear, 1, 13, transposed, TRANSPOSE);
            add::<0>(simd, &mut sums, (linear, tap0, tap1), params);
            add::<1>(simd, &mut sums, (linear, tap12, tap13), params);
        });
        unit!(2, |linear| {
            let [tap2, tap14] = pair!(linear, 2, 14, transposed, TRANSPOSE);
            let [tap3, tap15] = pair!(linear, 3, 15, transposed, TRANSPOSE);
            add::<2>(simd, &mut sums, (linear, tap2, tap3), params);
            add::<3>(simd, &mut sums, (linear, tap14, tap15), params);
            add::<4>(simd, &mut sums, (linear, tap3, tap15), params);
        });
        unit!(3, |linear| {
            let [tap8, tap10] = pair!(linear, 8, 10, mirrored, T_MIXED);
            add::<7>(simd, &mut sums, (linear, tap8, tap10), params);
        });
        unit!(4, |linear| {
            let [tap9, tap17] = pair!(linear, 9, 17, transposed, TRANSPOSE);
            add::<8>(simd, &mut sums, (linear, tap9, tap17), params);
        });
        unit!(5, |linear| {
            let [tap5, tap16] = pair!(linear, 5, 16, transposed, TRANSPOSE);
            add::<9>(simd, &mut sums, (linear, tap5, tap16), params);
        });
        error_index(simd, sums, params)
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn slot_rows_with(
    simd: Avx2,
    window: &TiledWindow<'_>,
    mut sink: ErrorRows<'_>,
    classes: i32x8<Avx2>,
    block: &GdfRunConfig,
    params: &GdfSymParams,
) {
    let range = window_range(simd, window, params.slot.mixed_bound, |low, high| {
        lane_range(simd, low, high)
    });
    let flat = range == 0;
    if params.unchanged(range, classes) {
        sink.keep(simd);
        return;
    }
    if flat {
        let bias = &params.bias;
        let init = [
            unpack_blocks(simd, i32x8::splat(simd, bias[0])),
            unpack_blocks(simd, i32x8::splat(simd, bias[1])),
            unpack_blocks(simd, (classes >> 2) + bias[2]),
        ];
        let pos = error_index(simd, init, params);
        sink.row(simd, 0, &pos, block);
        sink.row(simd, 1, &pos, block);
        return;
    }
    let gradient = unpack_blocks(simd, (classes >> 2) + params.slot.tap_bias[2]);
    let masks = [31, 30].map(|shift| (classes << shift >> 31).bitcast::<u16x16<Avx2>>());
    let clipped = params.slot.mixed_groups;
    macro_rules! rows {
        ($tier:ident, $transpose:ident) => {{
            let pos =
                row_index::<0, $tier, $transpose>(simd, window, &masks, &gradient, clipped, params);
            sink.row(simd, 0, &pos, block);
            let pos =
                row_index::<1, $tier, $transpose>(simd, window, &masks, &gradient, clipped, params);
            sink.row(simd, 1, &pos, block);
        }};
    }
    let transpose = if masks[0].simd_eq(0).all_true() {
        T_NONE
    } else if masks[0].simd_eq(u16::MAX).all_true() {
        T_ALL
    } else {
        T_MIXED
    };
    match (range == ROUGH, transpose) {
        (false, T_NONE) if range <= params.slot.linear_bound => rows!(LINEAR, T_NONE),
        (false, T_ALL) if range <= params.slot.linear_bound => rows!(LINEAR, T_ALL),
        (false, _) if range <= params.slot.linear_bound => rows!(LINEAR, T_MIXED),
        (false, T_NONE) => rows!(MIXED, T_NONE),
        (false, T_ALL) => rows!(MIXED, T_ALL),
        (false, _) => rows!(MIXED, T_MIXED),
        (true, T_NONE) => rows!(CLIPPED, T_NONE),
        (true, T_ALL) => rows!(CLIPPED, T_ALL),
        (true, _) => rows!(CLIPPED, T_MIXED),
    }
}
