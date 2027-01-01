// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! GDF row pairs with class-0 slots, tap permutations and signed dot products.

#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, kernel};
use fearless_simd::{Simd, i16x16, i32x8, prelude::*, u16x16};
use splot_core::tables::loop_restoration::{GDF_ALPHA, GDF_BIAS, GDF_WEIGHT};

use super::{
    ErrorRows, GDF_COORDS, GdfRunConfig, GdfSymParams, LINEAR_RANGE, ROUGH, RowPairs, TAP_REACH,
    TILE_SPAN, TILE_STRIDE, TiledWindow, window_range,
};

#[repr(C, align(32))]
pub(super) struct SlotParams {
    pub(super) bounds: [[[u16; 16]; 4]; GDF_COORDS.len()],
    pub(super) pair_weights: [[i16; 16]; PRODUCTS.len()],
    pub(super) linear_bound: u16,
    pub(super) mixed_bound: u16,
    pub(super) mixed_units: u32,
    pub(super) tap_bias: [i32; 3],
    pub(super) index_radix: i16,
    pub(super) index_radix_sq: i16,
    pub(super) index_offset: i16,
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
        let pair_weights = PRODUCTS.map(|(slot, sum)| {
            let (a, b) = TAP_PAIRS[slot];
            let pair = [table[sum][a][0], table[sum][b][0]];
            weight_sums[sum] += i32::from(pair[0]) + i32::from(pair[1]);
            core::array::from_fn(|lane| pair[lane & 1])
        });
        let bounds = UNITS.map(|taps| taps.iter().fold(LINEAR_RANGE, |b, &k| b.min(alpha[k][0])));
        let linear_bound = bounds.into_iter().fold(LINEAR_RANGE, u16::min);
        let mixed_bound = bounds
            .into_iter()
            .filter(|&b| {
                bounds
                    .iter()
                    .zip(UNITS)
                    .filter(|(limit, _)| **limit >= b)
                    .map(|(_, taps)| taps.len() / 2)
                    .sum::<usize>()
                    >= MIXED_PAIRS
            })
            .fold(0, u16::max);
        let mixed_units = bounds
            .into_iter()
            .enumerate()
            .fold(0, |mask, (i, b)| mask | (u32::from(b < mixed_bound) << i));
        Self {
            linear_bound,
            mixed_bound,
            mixed_units,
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

#[cfg(not(target_arch = "aarch64"))]
#[derive(Clone, Copy)]
pub(super) struct TargetRows(
    #[cfg(target_arch = "x86_64")] pub(super) Option<splot_core::simd::Avx512V4>,
);

#[cfg(not(target_arch = "aarch64"))]
impl<S: Simd> RowPairs<S> for TargetRows {
    #[cfg(test)]
    fn registration(
        self,
        isa: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>) {
        use crate::kernel_timing::KernelSource;
        #[cfg(target_arch = "x86_64")]
        if isa == splot_core::simd::SelectedBackend::Avx512 && self.0.is_some() {
            return (
                "gdf.inlane.avx512".into(),
                KernelSource::NativeSimd("avx512"),
            );
        }
        <InLane<true> as RowPairs<S>>::registration(InLane::<true>, isa)
    }

    #[inline(always)]
    fn rows(
        self,
        simd: S,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<S>,
        (block, params): (&GdfRunConfig, &GdfSymParams),
    ) {
        #[cfg(target_arch = "x86_64")]
        if let Some(v4) = self.0 {
            crate::avx512_v4::gdf_slot_rows(
                v4,
                window.0,
                sink.0,
                sink.1,
                classes.to_array(),
                params,
            );
            return;
        }
        slot_rows_with::<S, true>(simd, window, sink, classes, block, params);
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct InLane<const NATIVE: bool>;

#[cfg(test)]
impl<S: Simd, const NATIVE: bool> RowPairs<S> for InLane<NATIVE> {
    #[cfg(test)]
    fn registration(
        self,
        isa: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>) {
        use crate::kernel_timing::KernelSource;
        use splot_core::simd::SelectedBackend;
        let isa = if isa == SelectedBackend::Avx512 {
            SelectedBackend::Avx2
        } else {
            isa
        };
        if NATIVE && isa == SelectedBackend::Avx2 {
            ("gdf.inlane.avx2".into(), KernelSource::NativeSimd("avx2"))
        } else {
            (
                format!("gdf.fearless.{isa}"),
                KernelSource::generic(isa.as_str()),
            )
        }
    }

    #[inline(always)]
    fn rows(
        self,
        simd: S,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<S>,
        (block, params): (&GdfRunConfig, &GdfSymParams),
    ) {
        slot_rows_with::<S, NATIVE>(simd, window, sink, classes, block, params);
    }
}

/// Each product selects one tap pair and one of the three sums.
#[rustfmt::skip]
pub(super) const PRODUCTS: [(usize, usize); 15] = [
    (0, 0), (1, 1), (2, 0), (3, 1), (4, 2), (5, 0), (6, 1),
    (7, 0), (7, 1), (8, 0), (8, 1), (8, 2), (9, 0), (9, 1), (9, 2),
];

const TAP_PAIRS: [(usize, usize); 10] = [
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

#[inline(always)]
fn accumulate<S: Simd>(
    simd: S,
    sums: &mut Sums<S>,
    (slot, pair, negated): (usize, [i16x16<S>; 2], bool),
    params: &GdfSymParams,
) {
    macro_rules! add_pairs {
        ($($pair:literal)*) => {$(if PRODUCTS[$pair].0 == slot {
            const PAIR: usize = $pair;
            let weights = i16x16::from_slice(simd, &params.slot.pair_weights[PAIR]);
            let sum = &mut sums[PRODUCTS[PAIR].1];
            for (sum, half) in sum.iter_mut().zip(pair) {
                let product = simd.pairwise_dot_product_i16x16(half, weights);
                *sum = if negated { *sum - product } else { *sum + product };
            }
        })*};
    }
    add_pairs!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14);
}

#[inline]
fn add<S: Simd, const SLOT: usize>(
    simd: S,
    sums: &mut Sums<S>,
    (linear, a, b): (bool, i16x16<S>, i16x16<S>),
    params: &GdfSymParams,
) {
    splot_core::in_scope!(simd, {
        let pair = unpack_pairs(simd, a, b);
        accumulate(simd, sums, (SLOT, pair, !linear), params);
    });
}

#[cfg(target_arch = "x86_64")]
kernel!(
    #[inline(always)]
    fn x86_packed_digits(t: Avx2, low: i32x8<Avx2>, high: i32x8<Avx2>, scale: i16) -> i16x16<Avx2> {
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

#[inline(always)]
fn unpack_pairs<S: Simd>(simd: S, a: i16x16<S>, b: i16x16<S>) -> [i16x16<S>; 2] {
    let (a0, a1) = a.split();
    let (b0, b1) = b.split();
    [
        simd.combine_i16x8(a0.zip_low(b0), a1.zip_low(b1)),
        simd.combine_i16x8(a0.zip_high(b0), a1.zip_high(b1)),
    ]
}

/// Round signed products away from zero at half steps. The halves follow the
/// same 128-bit lane order as the tap pairs and the block gradients.
#[inline(always)]
fn packed_digits<S: Simd, const NATIVE: bool>(
    simd: S,
    low: i32x8<S>,
    high: i32x8<S>,
    scale: i16,
) -> i16x16<S> {
    #[cfg(target_arch = "x86_64")]
    if NATIVE && let fearless_simd::Level::Avx2(t) = simd.level() {
        return i16x16::load_array(
            simd,
            x86_packed_digits(
                t,
                i32x8::load_array(t, low.to_array()),
                i32x8::load_array(t, high.to_array()),
                scale,
            )
            .to_array(),
        );
    }

    let round = |sum: i32x8<S>| {
        let scaled = sum * (2 * i32::from(scale));
        (scaled + (scaled >> 31) + 32768) >> 16
    };
    let (a, b) = round(low).split();
    let (c, d) = round(high).split();
    simd.combine_i16x8(
        simd.saturating_narrow_i32x4(a, c),
        simd.saturating_narrow_i32x4(b, d),
    )
    .clamp(i16x16::splat(simd, -scale), i16x16::splat(simd, scale - 1))
}

#[inline(always)]
fn unpack_blocks<S: Simd>(simd: S, x: i32x8<S>) -> [i32x8<S>; 2] {
    let (a, b) = x.split();
    [
        simd.combine_i32x4(a.zip_low(a), b.zip_low(b)),
        simd.combine_i32x4(a.zip_high(a), b.zip_high(b)),
    ]
}

#[inline(always)]
fn lane_range<S: Simd>(simd: S, low: u16x16<S>, high: u16x16<S>) -> u16 {
    simd.reduce_max_u16x16(high) - simd.reduce_min_u16x16(low)
}

/// Keep the upper and lower differences on opposite sides of the i16 sign
/// boundary. SSE2 can then clip both with signed min and max. Their combined
/// offset is -513, so the final signed range is -1024..=-1.
pub(super) const ABOVE_OFFSET: u16 = 16384;
pub(super) const BELOW_OFFSET: u16 = COMB_OFFSET - ABOVE_OFFSET;
pub(super) const COMB_OFFSET: u16 = u16::MAX - 512;
const COMB_BIAS: i32 = 65536 - COMB_OFFSET as i32;

type Centers<S> = (u16x16<S>, u16x16<S>);
const ROW_SPAN: usize = TILE_SPAN - TILE_STRIDE;
type Sums<S> = [[i32x8<S>; 2]; 3];

#[inline(always)]
fn samples<S: Simd>(simd: S, row: &[u16; 28], col: usize) -> u16x16<S> {
    u16x16::from_slice(simd, &row[col..col + 16])
}

#[inline(always)]
fn tap_diffs<S: Simd, const TAP: usize>(
    simd: S,
    window: &TiledWindow<'_, ROW_SPAN>,
    (above, below): Centers<S>,
) -> (u16x16<S>, u16x16<S>) {
    let (dy, dx) = GDF_COORDS[TAP];
    let top = window.row(TAP_REACH - dy as usize);
    let bottom = window.row(TAP_REACH + dy as usize);
    (
        above - samples(simd, top, (TAP_REACH as isize - dx) as usize),
        below - samples(simd, bottom, (TAP_REACH as isize + dx) as usize),
    )
}

#[inline(always)]
fn clipped_sum<S: Simd>(
    simd: S,
    above: u16x16<S>,
    below: u16x16<S>,
    bounds: &[[u16; 16]; 4],
) -> i16x16<S> {
    let bound = |index: usize| u16x16::from_slice(simd, &bounds[index]);
    if S::u16s::LEN == 8 {
        let signed = |i| bound(i).bitcast::<i16x16<S>>();
        let a = above.bitcast::<i16x16<S>>().max(signed(0)).min(signed(1));
        let b = below.bitcast::<i16x16<S>>().max(signed(2)).min(signed(3));
        return (a + b).max(-1024).min(-1);
    }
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
#[inline(always)]
fn swap<S: Simd>(a: u16x16<S>, b: u16x16<S>, select: u16x16<S>) -> (u16x16<S>, u16x16<S>) {
    let exchanged = (a ^ b) & select;
    (a ^ exchanged, b ^ exchanged)
}

#[inline(always)]
fn linear_comb<S: Simd, const TAP: usize>(
    simd: S,
    window: &TiledWindow<'_, ROW_SPAN>,
    center2: u16x16<S>,
) -> u16x16<S> {
    let (dy, dx) = GDF_COORDS[TAP];
    let row = TAP_REACH;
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
#[inline(always)]
fn paired_combs<S: Simd, const K: usize, const T: usize, const SWAP: u8>(
    simd: S,
    window: &TiledWindow<'_, ROW_SPAN>,
    centers: Centers<S>,
    select: u16x16<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 2] {
    let (above, below) = tap_diffs::<S, K>(simd, window, centers);
    let (t_above, t_below) = tap_diffs::<S, T>(simd, window, centers);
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

#[inline(always)]
fn cycle_combs<
    S: Simd,
    const A: usize,
    const B: usize,
    const C: usize,
    const D: usize,
    const TRANSPOSE: u8,
>(
    simd: S,
    window: &TiledWindow<'_, ROW_SPAN>,
    centers: Centers<S>,
    [transposed, mirrored]: Masks<S>,
    params: &GdfSymParams,
) -> [i16x16<S>; 4] {
    let (a_above, a_below) = tap_diffs::<S, A>(simd, window, centers);
    let (b_above, b_below) = tap_diffs::<S, B>(simd, window, centers);
    let (c_above, c_below) = tap_diffs::<S, C>(simd, window, centers);
    let (d_above, d_below) = tap_diffs::<S, D>(simd, window, centers);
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

/// Taps that must pass the linearity test together, in row_index order.
#[rustfmt::skip]
const UNITS: [&[usize]; 6] = [
    &[4, 6, 7, 11], &[0, 1, 12, 13], &[2, 3, 14, 15], &[8, 10], &[9, 17], &[5, 16],
];
const MIXED_PAIRS: usize = 6;

#[inline(always)]
fn error_index<S: Simd, const NATIVE: bool>(
    simd: S,
    sums: Sums<S>,
    params: &GdfSymParams,
) -> [u16; 16] {
    let scale = params.scale;
    let [first, second, third] =
        sums.map(|[low, high]| packed_digits::<S, NATIVE>(simd, low, high, scale));
    let slot = &params.slot;
    (first * slot.index_radix_sq + second * slot.index_radix + third + slot.index_offset)
        .bitcast::<u16x16<S>>()
        .to_array()
}

#[inline(never)]
fn row_index<S: Simd, const NATIVE: bool, const TIER: u8, const TRANSPOSE: u8>(
    simd: S,
    window: &TiledWindow<'_, ROW_SPAN>,
    masks: &Masks<S>,
    gradient: &[i32x8<S>; 2],
    clipped: u32,
    params: &GdfSymParams,
) -> [u16; 16] {
    splot_core::in_scope!(simd, {
        let center = samples(simd, window.row(TAP_REACH), TAP_REACH);
        let centers = (center + ABOVE_OFFSET, center + BELOW_OFFSET);
        let center2 = centers.0 + centers.1;
        let [transposed, mirrored] = *masks;
        macro_rules! unit {
            ($unit:literal, |$linear:ident| $body:block) => {{
                if TIER == LINEAR || (TIER == MIXED && clipped & (1 << $unit) == 0) {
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
                    let k = linear_comb::<S, $k>(simd, window, center2);
                    let t = linear_comb::<S, $t>(simd, window, center2);
                    let (k, t) = match $swap {
                        T_NONE => (k, t),
                        T_ALL => (t, k),
                        _ => swap(k, t, $select),
                    };
                    [k.bitcast(), t.bitcast()]
                } else {
                    paired_combs::<S, $k, $t, $swap>(simd, window, centers, $select, params)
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
                    |tap: u16x16<S>| tap.bitcast::<i16x16<S>>()
                };
                let (a, b) = swap(
                    linear_comb::<S, 4>(simd, window, center2),
                    linear_comb::<S, 6>(simd, window, center2),
                    mirrored,
                );
                let (c, d) = swap(
                    linear_comb::<S, 7>(simd, window, center2),
                    linear_comb::<S, 11>(simd, window, center2),
                    mirrored,
                );
                let ((first, third), (second, fourth)) = match TRANSPOSE {
                    T_NONE => ((a, c), (b, d)),
                    T_ALL => ((c, a), (d, b)),
                    _ => (swap(a, c, transposed), swap(b, d, transposed)),
                };
                [comb(first), comb(second), comb(third), comb(fourth)]
            } else {
                cycle_combs::<S, 4, 6, 7, 11, TRANSPOSE>(simd, window, centers, *masks, params)
            };
            add::<S, 5>(simd, &mut sums, (linear, tap4, tap6), params);
            add::<S, 6>(simd, &mut sums, (linear, tap7, tap11), params);
        });
        unit!(1, |linear| {
            let [tap0, tap12] = pair!(linear, 0, 12, transposed, TRANSPOSE);
            let [tap1, tap13] = pair!(linear, 1, 13, transposed, TRANSPOSE);
            add::<S, 0>(simd, &mut sums, (linear, tap0, tap1), params);
            add::<S, 1>(simd, &mut sums, (linear, tap12, tap13), params);
        });
        unit!(2, |linear| {
            let [tap2, tap14] = pair!(linear, 2, 14, transposed, TRANSPOSE);
            let [tap3, tap15] = pair!(linear, 3, 15, transposed, TRANSPOSE);
            add::<S, 2>(simd, &mut sums, (linear, tap2, tap3), params);
            add::<S, 3>(simd, &mut sums, (linear, tap14, tap15), params);
            add::<S, 4>(simd, &mut sums, (linear, tap3, tap15), params);
        });
        unit!(3, |linear| {
            let [tap8, tap10] = pair!(linear, 8, 10, mirrored, T_MIXED);
            add::<S, 7>(simd, &mut sums, (linear, tap8, tap10), params);
        });
        unit!(4, |linear| {
            let [tap9, tap17] = pair!(linear, 9, 17, transposed, TRANSPOSE);
            add::<S, 8>(simd, &mut sums, (linear, tap9, tap17), params);
        });
        unit!(5, |linear| {
            let [tap5, tap16] = pair!(linear, 5, 16, transposed, TRANSPOSE);
            add::<S, 9>(simd, &mut sums, (linear, tap5, tap16), params);
        });
        error_index::<S, NATIVE>(simd, sums, params)
    })
}

#[inline(always)]
fn slot_rows_with<S: Simd, const NATIVE: bool>(
    simd: S,
    window: &TiledWindow<'_>,
    mut sink: ErrorRows<'_>,
    classes: i32x8<S>,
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
        let pos = error_index::<S, NATIVE>(simd, init, params);
        sink.row(0, &pos, block);
        *sink.0[1] = *sink.0[0];
        return;
    }
    let gradient = unpack_blocks(simd, (classes >> 2) + params.slot.tap_bias[2]);
    let masks = [31, 30].map(|shift| (classes << shift >> 31).bitcast::<u16x16<S>>());
    let clipped = params.slot.mixed_units;
    macro_rules! rows {
        ($tier:ident, $transpose:ident) => {{
            for (row, data) in window
                .0
                .array_windows::<ROW_SPAN>()
                .step_by(TILE_STRIDE)
                .enumerate()
            {
                let pos = row_index::<S, NATIVE, $tier, $transpose>(
                    simd,
                    &TiledWindow(data),
                    &masks,
                    &gradient,
                    clipped,
                    params,
                );
                sink.row(row, &pos, block);
            }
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
