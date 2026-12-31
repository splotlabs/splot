// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AArch64 NEON GDF row-pair kernel: native `tbl` lookups and fused `smlal` MACs.

use core::arch::aarch64::*;

use fearless_simd::{Neon, Simd, i32x8, kernel, prelude::*, u8x16, u16x8, u16x16};

use splot_core::tables::loop_restoration::GDF_WEIGHT;

use super::{
    ErrorRows, GDF_COORDS, GdfRunConfig, GdfSymParams, LINEAR_RANGE, RowPairs, TAP_REACH,
    TILE_SPAN, TILE_STRIDE, TiledWindow, gdf_tables, window_range,
};

const OUTER_TAPS: [usize; 4] = [0, 1, 12, 13];
type HalfSums<S> = [i32x8<S>; 3];
const LANE_ZERO_WEIGHTS: u64 = {
    let mut mask = 0;
    let mut bit = 0;
    while bit < 3 * GDF_COORDS.len() {
        let (sum, k) = (bit / GDF_COORDS.len(), bit % GDF_COORDS.len());
        let mut zero = true;
        let mut table = 0;
        while table < GDF_WEIGHT.len() * GDF_WEIGHT[0].len() {
            let weights = &GDF_WEIGHT[table / GDF_WEIGHT[0].len()][table % GDF_WEIGHT[0].len()];
            let mut class = 0;
            while class < 4 {
                let row = if sum < 2 { sum ^ (class & 1) } else { sum };
                zero &= weights[row][k][class] == 0;
                class += 1;
            }
            table += 1;
        }
        if zero {
            mask |= 1 << bit;
        }
        bit += 1;
    }
    mask
};

pub(super) struct LaneParams {
    clip_limit: u16,
    lane_alpha: [[u16; 8]; GDF_COORDS.len() / 2],
    lane_weights: [[[i16; 8]; GDF_COORDS.len() / 2]; 3],
    outer_limit: u16,
}

impl LaneParams {
    pub(super) fn new(block: &GdfRunConfig, scale: i16) -> Self {
        let gdf = gdf_tables();
        let alpha = &gdf.alpha[block.ref_dst_idx][block.qp_idx];
        let table = &gdf.weight[block.ref_dst_idx][block.qp_idx];
        let weight = |sum: usize, k: usize, class: usize| {
            table[if sum < 2 { sum ^ (class & 1) } else { sum }][k][class] * 2 * scale
        };
        Self {
            clip_limit: alpha[..GDF_COORDS.len()]
                .iter()
                .flatten()
                .fold(LINEAR_RANGE, |limit, &a| limit.min(a)),
            lane_alpha: core::array::from_fn(|pair| {
                core::array::from_fn(|lane| alpha[2 * pair + lane / 4][lane % 4])
            }),
            lane_weights: core::array::from_fn(|sum| {
                core::array::from_fn(|pair| {
                    core::array::from_fn(|lane| weight(sum, 2 * pair + lane / 4, lane % 4))
                })
            }),
            outer_limit: OUTER_TAPS
                .into_iter()
                .flat_map(|k| alpha[k])
                .fold(LINEAR_RANGE, u16::min),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct NativeRough;

impl RowPairs<Neon> for NativeRough {
    #[cfg(test)]
    fn registration(
        self,
        _: splot_core::simd::SelectedBackend,
    ) -> (String, crate::kernel_timing::KernelSource<'static>) {
        (
            "gdf.neon".into(),
            crate::kernel_timing::KernelSource::NativeSimd("neon"),
        )
    }

    #[inline(always)]
    fn rows(
        self,
        simd: Neon,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<Neon>,
        (block, params): (&GdfRunConfig, &GdfSymParams),
    ) {
        rough_rows_neon(simd, window, sink, classes, block, params);
    }
}

#[inline]
#[target_feature(enable = "neon")]
fn to_i32x2(t: Neon, v: i32x8<Neon>) -> [int32x4_t; 2] {
    let (lo, hi) = t.split_i32x8(v);
    [lo.into(), hi.into()]
}

kernel!(
    #[inline(always)]
    fn lane_range(t: Neon, low: u16x16<Neon>, high: u16x16<Neon>) -> u16 {
        let (lo0, lo1) = t.split_u16x16(low);
        let (hi0, hi1) = t.split_u16x16(high);
        vmaxvq_u16(vmaxq_u16(hi0.into(), hi1.into()))
            - vminvq_u16(vminq_u16(lo0.into(), lo1.into()))
    }
);

#[inline]
#[target_feature(enable = "neon")]
fn rough_index_neon(sums: [[int32x4_t; 2]; 3], odd: uint16x8_t, scale: i16) -> uint16x8_t {
    let round = vdupq_n_s32(1 << 15);
    let min_s = vdupq_n_s16(-scale);
    let max_s = vdupq_n_s16(scale - 1);
    let quant = |[lo, hi]: [int32x4_t; 2]| {
        let a = vsraq_n_s32::<31>(vaddq_s32(lo, round), lo);
        let b = vsraq_n_s32::<31>(vaddq_s32(hi, round), hi);
        let d = vshrn_high_n_s32::<16>(vshrn_n_s32::<16>(a), b);
        vminq_s16(vmaxq_s16(d, min_s), max_s)
    };
    let [d0, d1, d2] = sums.map(quant);
    let first = vbslq_s16(odd, d1, d0);
    let second = vbslq_s16(odd, d0, d1);
    let radix = vdupq_n_s16(2 * scale);
    let offset = vdupq_n_s16((scale * (2 * scale) + scale) * (2 * scale) + scale);
    vreinterpretq_u16_s16(vaddq_s16(
        vmlaq_s16(
            vmlaq_s16(d2, first, vdupq_n_s16(4 * scale * scale)),
            second,
            radix,
        ),
        offset,
    ))
}

#[inline]
#[target_feature(enable = "neon")]
fn rough_half_neon<const CLIP: bool, const COMB: bool, const OUTER: bool>(
    t: Neon,
    window: &TiledWindow<'_>,
    (index, odd, start): (uint8x16_t, uint16x8_t, usize),
    init: &HalfSums<Neon>,
    params: &GdfSymParams,
) -> [uint16x8_t; 2] {
    let half = &window.0[start..start + TILE_SPAN - 8];
    let load = |row: usize, col: usize| -> int16x8_t {
        let at = row * TILE_STRIDE + col;
        vreinterpretq_s16_u16(u16x8::from_slice(t, &half[at..at + 8]).into())
    };
    let init_pair = [
        to_i32x2(t, init[0]),
        to_i32x2(t, init[1]),
        to_i32x2(t, init[2]),
    ];
    let mut sums = [init_pair, init_pair];
    let index_odd = vaddq_u8(index, vdupq_n_u8(8));
    let lookup_u16 = |table: &[u16; 8], is_odd: bool| {
        let tbl = vreinterpretq_u8_u16(u16x8::from_slice(t, table).into());
        vreinterpretq_s16_u8(vqtbl1q_u8(tbl, if is_odd { index_odd } else { index }))
    };
    let lookup_i16 = |table: &[i16; 8], is_odd: bool| {
        let tbl = vreinterpretq_u8_s16(fearless_simd::i16x8::from_slice(t, table).into());
        vreinterpretq_s16_u8(vqtbl1q_u8(tbl, if is_odd { index_odd } else { index }))
    };
    let centers = [load(TAP_REACH, TAP_REACH), load(TAP_REACH + 1, TAP_REACH)];
    let centers2 = [
        vaddq_s16(centers[0], centers[0]),
        vaddq_s16(centers[1], centers[1]),
    ];
    let (zero, comb_lo, comb_hi) = (vdupq_n_s16(0), vdupq_n_s16(-512), vdupq_n_s16(511));

    macro_rules! taps {
        ($($k:literal)*) => {$({
            const K: usize = $k;
            let do_clip = CLIP && (OUTER || !OUTER_TAPS.contains(&K));
            let (dy, dx) = GDF_COORDS[K];
            let (alpha, low) = if do_clip {
                let a = lookup_u16(&params.neon.lane_alpha[K / 2], K & 1 != 0);
                (a, vsubq_s16(zero, a))
            } else {
                (zero, zero)
            };
            macro_rules! w_slot {
                ($s:literal) => {
                    if LANE_ZERO_WEIGHTS >> ($s * GDF_COORDS.len() + K) & 1 == 0 {
                        lookup_i16(&params.neon.lane_weights[$s][K / 2], K & 1 != 0)
                    } else {
                        zero
                    }
                };
            }
            let (w0, w1, w2) = (w_slot!(0), w_slot!(1), w_slot!(2));
            for row in 0..2 {
                let at = TAP_REACH + row;
                let above = load(at - dy as usize, (TAP_REACH as isize - dx) as usize);
                let below = load(at + dy as usize, (TAP_REACH as isize + dx) as usize);
                let comb = if do_clip {
                    let c = centers[row];
                    vaddq_s16(vminq_s16(vmaxq_s16(vsubq_s16(above, c), low), alpha), vminq_s16(vmaxq_s16(vsubq_s16(below, c), low), alpha))
                } else {
                    vsubq_s16(vaddq_s16(above, below), centers2[row])
                };
                let comb = if COMB { vminq_s16(vmaxq_s16(comb, comb_lo), comb_hi) } else { comb };
                let comb_lo_half = vget_low_s16(comb);
                macro_rules! mac {
                    ($s:literal, $w:expr) => {
                        if LANE_ZERO_WEIGHTS >> ($s * GDF_COORDS.len() + K) & 1 == 0 {
                            sums[row][$s][0] = vmlal_s16(sums[row][$s][0], comb_lo_half, vget_low_s16($w));
                            sums[row][$s][1] = vmlal_high_s16(sums[row][$s][1], comb, $w);
                        }
                    };
                }
                mac!(0, w0);
                mac!(1, w1);
                mac!(2, w2);
            }
        })*};
    }
    let _ = OUTER_TAPS;
    taps!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17);
    [
        rough_index_neon(sums[0], odd, params.scale),
        rough_index_neon(sums[1], odd, params.scale),
    ]
}

const HALF_INDEX: [u8; 16] = [0, 1, 0, 1, 4, 5, 4, 5, 8, 9, 8, 9, 12, 13, 12, 13];

#[inline]
#[target_feature(enable = "neon")]
fn write_error_pair(table: &[i8; 1 << 16], lo: uint16x8_t, hi: uint16x8_t, dst: &mut [i8; 16]) {
    macro_rules! pack8 {
        ($v:expr, $out:expr) => {{
            macro_rules! lane {
                ($i:literal) => {
                    u64::from(table[usize::from(vgetq_lane_u16::<$i>($v))] as u8) << (8 * $i)
                };
            }
            let w = lane!(0)
                | lane!(1)
                | lane!(2)
                | lane!(3)
                | lane!(4)
                | lane!(5)
                | lane!(6)
                | lane!(7);
            *$out = w.to_le_bytes().map(|b| b as i8);
        }};
    }
    if let [d0, d1] = dst.as_chunks_mut::<8>().0 {
        pack8!(lo, d0);
        pack8!(hi, d1);
    }
}

kernel!(
    #[inline(never)]
    fn rough_rows_neon(
        simd: Neon,
        window: &TiledWindow<'_>,
        sink: ErrorRows<'_>,
        classes: i32x8<Neon>,
        _block: &GdfRunConfig,
        params: &GdfSymParams,
    ) {
        let mut sink = sink;
        let range = window_range(simd, window, LINEAR_RANGE, |low, high| {
            lane_range(simd, low, high)
        });
        if params.unchanged(range, classes) {
            sink.keep(simd);
            return;
        }
        let factor = 2 * i32::from(params.scale);
        let odd = (classes & 1).simd_ne(i32x8::splat(simd, 0));
        let [b0, b1, b2] = params.bias.map(|bias| i32x8::splat(simd, bias * factor));
        let sums = [
            odd.select(b1, b0),
            odd.select(b0, b1),
            (classes >> 2) * factor + b2,
        ];
        let interleaved = sums.map(|sum| simd.interleave_i32x8(sum, sum));
        let init0: HalfSums<Neon> = [interleaved[0].0, interleaved[1].0, interleaved[2].0];
        let init1: HalfSums<Neon> = [interleaved[0].1, interleaved[1].1, interleaved[2].1];
        let class = (classes & 3) * 0x202 + 0x100;
        let (low, high) = simd.split_u8x32(class.bitcast::<fearless_simd::u8x32<Neon>>());
        let pattern = u8x16::from_slice(simd, &HALF_INDEX);
        let index: [uint8x16_t; 2] =
            [low, high].map(|blocks| simd.swizzle_dyn_within_blocks_u8x16(blocks, pattern).into());
        let parity: [uint16x8_t; 2] = index.map(|idx| {
            let u = vreinterpretq_u16_u8(idx);
            vtstq_u16(u, vdupq_n_u16(2))
        });
        macro_rules! halves {
            ($c:literal, $b:literal, $o:literal) => {{
                let [h00, h01] = rough_half_neon::<$c, $b, $o>(
                    simd,
                    window,
                    (index[0], parity[0], 0),
                    &init0,
                    params,
                );
                let [h10, h11] = rough_half_neon::<$c, $b, $o>(
                    simd,
                    window,
                    (index[1], parity[1], 8),
                    &init1,
                    params,
                );
                [[h00, h10], [h01, h11]]
            }};
        }
        let pairs = match range {
            0 => {
                let p0 = rough_index_neon(
                    [
                        to_i32x2(simd, init0[0]),
                        to_i32x2(simd, init0[1]),
                        to_i32x2(simd, init0[2]),
                    ],
                    parity[0],
                    params.scale,
                );
                let p1 = rough_index_neon(
                    [
                        to_i32x2(simd, init1[0]),
                        to_i32x2(simd, init1[1]),
                        to_i32x2(simd, init1[2]),
                    ],
                    parity[1],
                    params.scale,
                );
                [[p0, p1], [p0, p1]]
            }
            _ if range > LINEAR_RANGE => halves!(true, true, true),
            _ if range > params.neon.outer_limit => halves!(true, false, true),
            _ if range > params.neon.clip_limit => halves!(true, false, false),
            _ => halves!(false, false, false),
        };
        let table = sink.1;
        if let Some(err0) = sink.0.get_mut(0) {
            write_error_pair(table, pairs[0][0], pairs[0][1], err0);
        }
        if let Some(err1) = sink.0.get_mut(1) {
            write_error_pair(table, pairs[1][0], pairs[1][1], err1);
        }
    }
);
