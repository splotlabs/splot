// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.6 MHCCP parameter derivation helpers.

use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase, SimdIntWiden as _, i16x8, i32x8, u16x8,
};
use splot_core::simd::SimdBackend;

use crate::{BitDepth, ReconSample};

/// The AV2 § 7.13.6 MHCCP fixed-point precision, in bits.
pub const MHCCP_BITS: u32 = 16;
pub(crate) const MHCCP_PARAM_COUNT: usize = 3;
const DIV_PREC_BITS: u32 = 14;
const DIV_PREC_BITS_POW2: u32 = 8;
const DIV_SLOT_BITS: u32 = 3;
const DIV_INTR_BITS: u32 = DIV_PREC_BITS - DIV_SLOT_BITS;
#[doc = "AV2 § 7.13.6 `get_division_scale_shift` lookup tables."]
const DIVISION_POW2_W: [i32; 8] = [214, 153, 113, 86, 67, 53, 43, 35];
const DIVISION_POW2_O: [i32; 8] = [4822, 5952, 6624, 6792, 6408, 5424, 3792, 1466];
const DIVISION_POW2_B: [i32; 8] = [12784, 12054, 11670, 11583, 11764, 12195, 12870, 13782];

/// One edge of the AV2 § 7.13.7 reference samples of an MHCCP block: the `v`0` and the centre luma `CflRef0`j` of each sample, in Q3 (eight times the luma reference).
#[derive(Clone, Copy, Default)]
pub struct MhccpEdge<'a> {
    /// `v`0` of each sample, in Q3.
    pub linear: &'a [i16],
    /// The centre luma of each sample, in Q3, as many as `Self::linear`.
    pub centre: &'a [i16],
}

const UPPER_TRIANGLE: [(usize, usize); 6] = [(0, 0), (0, 1), (0, 2), (1, 1), (1, 2), (2, 2)];

#[inline]
fn gather_mhccp_sums<S: Simd, const N: usize>(
    simd: S,
    edges: [MhccpEdge<'_>; 2],
    chroma: [[&[u16]; 2]; N],
    bits: u32,
) -> (LumaSums, [[i32; 3]; N]) {
    let mut luma = LumaSums::default();
    let mut cross = [[0i32; 3]; N];
    let mut lanes = LaneSums::new(simd);
    for (e, edge) in edges.iter().enumerate() {
        let len = edge.linear.len().min(edge.centre.len());
        let targets = chroma.map(|plane| &plane[e][..plane[e].len().min(len)]);
        let luma = [&edge.linear[..len], &edge.centre[..len]];
        for at in (0..len).step_by(8) {
            let n = (len - at).min(8);
            let targets = targets.map(|samples| {
                let v = u16x8::load_array(simd, lanes8(samples, at));
                let (low, high) = simd.widen_u16x8(v);
                simd.combine_u32x4(low, high).bitcast()
            });
            let [linear, centre] = luma.map(|samples| lanes8(samples, at));
            lanes.add(luma_terms(simd, bits, &linear, &centre), targets, n);
        }
    }
    lanes.reduce_into(simd, &mut luma, &mut cross);
    (luma, cross)
}

/// Derives the three MHCCP model parameters of each chroma plane in `chroma` from the § 7.13.7 reference samples of `edges` (above, then left), whose targets `CflRef`1` are `chromaplane`, at least as long as the edge; the luma statistics are gathered once for all planes.
#[must_use]
pub fn derive_mhccp_params_with<const N: usize>(
    backend: SimdBackend,
    edges: [MhccpEdge<'_>; 2],
    chroma: [[&[u16]; 2]; N],
    bit_depth: BitDepth,
) -> [[i32; MHCCP_PARAM_COUNT]; N] {
    let bits = u32::from(bit_depth.bits());
    let (luma, cross) =
        splot_core::with_simd!(backend, simd => gather_mhccp_sums(simd, edges, chroma, bits));
    if luma.count == 0 {
        return [[0, 0, 1i32 << MHCCP_BITS]; N];
    }
    let mid = 1i32 << (bits - 1);
    let [s00, s01, s11, s0, s1] = luma.sums;
    let mut ata = [
        [s00, s01, s0.wrapping_mul(mid)],
        [0, s11, s1.wrapping_mul(mid)],
        [
            0,
            0,
            (luma.count as i32).wrapping_mul(mid).wrapping_mul(mid),
        ],
    ];
    let mut b = cross.map(|c| [c[0], c[1], c[2].wrapping_mul(mid)]);
    let matrix_shift = MHCCP_BITS as i32 + 6 - 2 * bits as i32 - ceil_log2_usize(luma.count) as i32;
    if matrix_shift != 0 {
        let shift = matrix_shift.unsigned_abs();
        let scale = |v: &mut i32| {
            *v = if matrix_shift > 0 {
                v.saturating_mul(1i32 << shift)
            } else {
                *v >> shift
            };
        };
        for (row, col) in UPPER_TRIANGLE {
            scale(&mut ata[row][col]);
        }
        b.iter_mut().flatten().for_each(scale);
    }
    solve_mhccp(ata, b, bit_depth)
}

#[derive(Debug, Default)]
struct LumaSums {
    sums: [i32; 5],
    count: usize,
}

struct LaneSums<S: Simd, const N: usize> {
    luma: [i32x8<S>; 5],
    cross: [[i32x8<S>; 3]; N],
    count: usize,
}

impl<S: Simd, const N: usize> LaneSums<S, N> {
    #[inline]
    fn new(simd: S) -> Self {
        let zero = i32x8::splat(simd, 0);
        Self {
            luma: [zero; 5],
            cross: [[zero; 3]; N],
            count: 0,
        }
    }

    #[inline]
    fn add(&mut self, [v0, v1]: [i32x8<S>; 2], targets: [i32x8<S>; N], count: usize) {
        for (acc, term) in self
            .luma
            .iter_mut()
            .zip([v0 * v0, v0 * v1, v1 * v1, v0, v1])
        {
            *acc += term;
        }
        for (acc, t) in self.cross.iter_mut().zip(targets) {
            for (acc, term) in acc.iter_mut().zip([v0 * t, v1 * t, t]) {
                *acc += term;
            }
        }
        self.count += count;
    }

    #[inline]
    fn reduce_into(self, simd: S, luma: &mut LumaSums, cross: &mut [[i32; 3]; N]) {
        let reduce = |lanes: i32x8<S>| {
            let (low, high) = simd.split_i32x8(lanes);
            simd.reduce_sum_i32x4(low + high)
        };
        for (sum, acc) in luma.sums.iter_mut().zip(self.luma) {
            *sum = sum.wrapping_add(reduce(acc));
        }
        for (sums, acc) in cross.iter_mut().zip(self.cross) {
            for (sum, acc) in sums.iter_mut().zip(acc) {
                *sum = sum.wrapping_add(reduce(acc));
            }
        }
        luma.count += self.count;
    }
}

fn solve_mhccp<const N: usize>(
    ata: [[i32; MHCCP_PARAM_COUNT]; MHCCP_PARAM_COUNT],
    mut b: [[i32; MHCCP_PARAM_COUNT]; N],
    bit_depth: BitDepth,
) -> [[i32; MHCCP_PARAM_COUNT]; N] {
    if N == 0 {
        return [[0; MHCCP_PARAM_COUNT]; N];
    }
    let reg = 2i32 << (u32::from(bit_depth.bits()) - 8);
    let mut c = core::array::from_fn(|row| {
        core::array::from_fn(|col| {
            let v = ata[row.min(col)][row.max(col)];
            if row == col { v.saturating_add(reg) } else { v }
        })
    });
    eliminate::<0, N>(&mut c, &mut b);
    eliminate::<1, N>(&mut c, &mut b);
    eliminate::<2, N>(&mut c, &mut b);
    b.map(|b| {
        let mut params = [0i32; MHCCP_PARAM_COUNT];
        for row in (0..MHCCP_PARAM_COUNT).rev() {
            let mut value = b[row];
            for col in row + 1..MHCCP_PARAM_COUNT {
                value =
                    value.saturating_sub(mul_fixed32_adapt(c[row][col], params[col], MHCCP_BITS));
            }
            params[row] = value;
        }
        params
    })
}

#[inline(always)]
fn eliminate<const I: usize, const N: usize>(
    c: &mut [[i32; MHCCP_PARAM_COUNT]; MHCCP_PARAM_COUNT],
    b: &mut [[i32; MHCCP_PARAM_COUNT]; N],
) {
    let diag = c[I][I].unsigned_abs().max(1);
    let (scale, shift) = mhccp_division_scale_shift(diag);
    for value in c[I].iter_mut().skip(I + 1) {
        *value = mul_fixed32_adapt(*value, scale, shift);
    }
    for b in &mut *b {
        b[I] = mul_fixed32_adapt(b[I], scale, shift);
    }
    let pivot = c[I];
    for j in I + 1..MHCCP_PARAM_COUNT {
        let factor = c[j][I];
        for col in I + 1..MHCCP_PARAM_COUNT {
            c[j][col] = c[j][col].saturating_sub(mul_fixed32_adapt(factor, pivot[col], MHCCP_BITS));
        }
        for b in &mut *b {
            b[j] = b[j].saturating_sub(mul_fixed32_adapt(factor, b[I], MHCCP_BITS));
        }
    }
}

fn mhccp_division_scale_shift(denom: u32) -> (i32, u32) {
    let shift = denom.checked_ilog2().unwrap_or(0);
    let delta = shift as i32 - DIV_PREC_BITS as i32;
    let normalized = if delta >= 0 {
        let right = delta as u32;
        let bias = right.checked_sub(1).map_or(0, |bits| 1u32 << bits);
        (denom.saturating_add(bias) >> right) as i32
    } else {
        (denom << (-delta) as u32) as i32
    };
    let norm_diff =
        normalized.clamp(1, (1i32 << (DIV_PREC_BITS + 1)) - 1) & ((1i32 << DIV_PREC_BITS) - 1);
    let index = ((norm_diff >> DIV_INTR_BITS) as usize).min(DIVISION_POW2_W.len() - 1);
    let diff = norm_diff - DIVISION_POW2_O[index];
    let sq = diff.saturating_mul(diff) >> DIV_PREC_BITS;
    let scale = (((DIVISION_POW2_W[index].saturating_mul(sq)) >> DIV_PREC_BITS_POW2) - (diff >> 1)
        + DIVISION_POW2_B[index])
        << (MHCCP_BITS - DIV_PREC_BITS);
    (scale, shift)
}

/// The § 7.13.6 per-sample MHCCP prediction for one block's parameters.
#[derive(Clone, Copy, Debug)]
pub struct MhccpPredictor {
    params: [i32; MHCCP_PARAM_COUNT],
    offset: i32,
    bits: u32,
    max: i32,
    narrow: bool,
}

impl MhccpPredictor {
    /// Resolves the constant `vec`2` term of § 7.13.6 once per block.
    #[must_use]
    pub fn new(params: [i32; MHCCP_PARAM_COUNT], bit_depth: BitDepth) -> Self {
        let bits = u32::from(bit_depth.bits());
        let mid = 1i32 << (bits - 1);
        let narrow = params[..2].iter().all(|&p| bit_width_abs(p) + bits <= 29);
        Self {
            params,
            offset: mul_fixed32_adapt(params[2], mid, MHCCP_BITS),
            bits,
            max: i32::from(bit_depth.max_sample()),
            narrow,
        }
    }

    /// Predicts chroma from Q3 luma `linear` and `centre` into `out` at `stride`. The width is 4 or a multiple of 8. Invalid shapes, short buffers and overlapping output rows return `false` without writes.
    #[must_use]
    pub fn predict_block_with<T: ReconSample>(
        &self,
        backend: SimdBackend,
        linear: &[i16],
        centre: &[i16],
        width: usize,
        out: &mut [T],
        stride: usize,
    ) -> bool {
        Self::predict_planes_with(backend, [self], linear, centre, width, [(out, stride)])
    }

    /// `Self::predict_block_with` of the `N` planes of `predictors`, which share the block's luma, in one pass over it.
    #[must_use]
    pub fn predict_planes_with<T: ReconSample, const N: usize>(
        backend: SimdBackend,
        predictors: [&Self; N],
        linear: &[i16],
        centre: &[i16],
        width: usize,
        outs: [(&mut [T], usize); N],
    ) -> bool {
        let size = centre.len();
        if size == 0 || !size.is_multiple_of(8) || size > linear.len() {
            return false;
        }
        let last_row = match width {
            4 => size / 4 - 1,
            w if w != 0 && w.is_multiple_of(8) && size.is_multiple_of(w) => size / w - 1,
            _ => return false,
        };
        if outs.iter().any(|(out, stride)| {
            out.len() < width
                || (last_row != 0
                    && (*stride < width || last_row.saturating_mul(*stride) > out.len() - width))
        }) {
            return false;
        }
        let strides = outs.each_ref().map(|out| out.1);
        let bits = predictors.first().map_or(8, |p| p.bits);
        macro_rules! run {
            ($slice_mut:ident) => {{
                let outs = outs.map(|out| T::$slice_mut(out.0).unwrap_or_default());
                if predictors.iter().any(|p| !p.narrow) {
                    splot_core::with_simd!(backend, simd => predict_rows::<_, _, N, true>(simd, bits, predictors, linear, centre, width, outs, strides));
                } else {
                    splot_core::with_simd!(backend, simd => predict_rows::<_, _, N, false>(simd, bits, predictors, linear, centre, width, outs, strides));
                }
            }};
        }
        if T::u16_slice(&[T::default()]).is_some() {
            run!(u16_slice_mut);
        } else {
            run!(u8_slice_mut);
        }
        true
    }
}

#[derive(Clone, Copy)]
struct PlaneLanes<S: Simd> {
    params: [i32x8<S>; 2],
    wide: Option<[i32; 2]>,
    offset: i32x8<S>,
    max: i32x8<S>,
}

impl<S: Simd> PlaneLanes<S> {
    #[inline(always)]
    fn store8<P: PredictedSample, const WIDE: bool>(
        self,
        simd: S,
        out: &mut [P],
        [linear, square]: [i32x8<S>; 2],
    ) {
        let t = match self.wide.filter(|_| WIDE) {
            None => {
                let round =
                    |x: i32x8<S>| (x + (1i32 << (MHCCP_BITS - 1)) + (x >> 31)) >> MHCCP_BITS;
                round(linear * self.params[0]) + round(square * self.params[1])
            }
            Some([bits0, bits1]) => {
                adapt_lanes(simd, self.params[0], bits0, linear)
                    + adapt_lanes(simd, self.params[1], bits1, square)
            }
        };
        P::store8(
            simd,
            out,
            (t + self.offset).max(i32x8::splat(simd, 0)).min(self.max),
        );
    }
}

#[inline]
fn adapt_lanes<S: Simd>(simd: S, param: i32x8<S>, bits: i32, v: i32x8<S>) -> i32x8<S> {
    splot_core::in_scope!(simd, {
        let zero = i32x8::splat(simd, 0);
        let exponent = simd
            .cvt_f32_i32x8(v.max(i32x8::splat(simd, 1)))
            .bitcast::<i32x8<S>>()
            >> 23;
        let need = (exponent + (bits - 126 - 29)).max(zero);
        let s1 = need >> 1;
        let product = simd.shrv_i32x8(param, s1) * simd.shrv_i32x8(v, need - s1);
        let adjust = i32x8::splat(simd, MHCCP_BITS as i32) - need;
        let half = simd.shlv_i32x8(i32x8::splat(simd, 1), (adjust - 1).max(zero));
        let rounded = simd.shrv_i32x8(product.abs() + half, adjust.max(zero));
        let rounded = product.simd_lt(zero).select(zero - rounded, rounded);
        adjust.simd_gt(zero).select(rounded, product)
    })
}

#[inline]
fn predict_rows<S: Simd, P: PredictedSample, const N: usize, const WIDE: bool>(
    simd: S,
    bits: u32,
    predictors: [&MhccpPredictor; N],
    linear: &[i16],
    centre: &[i16],
    width: usize,
    mut outs: [&mut [P]; N],
    strides: [usize; N],
) {
    let lanes = predictors.map(|predictor| PlaneLanes {
        params: [0, 1].map(|k| i32x8::splat(simd, predictor.params[k])),
        wide: (!predictor.narrow)
            .then(|| [0, 1].map(|k| bit_width_abs(predictor.params[k]) as i32)),
        offset: i32x8::splat(simd, predictor.offset),
        max: i32x8::splat(simd, predictor.max),
    });
    if width == 4 {
        let groups = linear
            .as_chunks::<8>()
            .0
            .iter()
            .zip(centre.as_chunks::<8>().0);
        for (pair, (linear, centre)) in groups.enumerate() {
            let terms = luma_terms(simd, bits, linear, centre);
            for ((lanes, out), stride) in lanes.iter().zip(&mut outs).zip(strides) {
                let mut rows = [P::from_clipped(0); 8];
                lanes.store8::<P, WIDE>(simd, &mut rows, terms);
                let start = 2 * pair * stride;
                out[start..start + 4].copy_from_slice(&rows[..4]); // splot-copy-ok: publish a 4-wide MHCCP row
                out[start + stride..start + stride + 4].copy_from_slice(&rows[4..]); // splot-copy-ok: publish a 4-wide MHCCP row
            }
        }
        return;
    }
    let rows = linear.chunks_exact(width).zip(centre.chunks_exact(width));
    for (row, (linear, centre)) in rows.enumerate() {
        let groups = linear
            .as_chunks::<8>()
            .0
            .iter()
            .zip(centre.as_chunks::<8>().0);
        for (group, (linear, centre)) in groups.enumerate() {
            let terms = luma_terms(simd, bits, linear, centre);
            for ((lanes, out), stride) in lanes.iter().zip(&mut outs).zip(strides) {
                let at = row * stride + 8 * group;
                lanes.store8::<P, WIDE>(simd, &mut out[at..at + 8], terms);
            }
        }
    }
}

/// A predicted sample type (`u8` or `u16`) that MHCCP and CfL lanes store into.
pub trait PredictedSample: ReconSample {
    /// Stores eight samples already clipped to the sample range.
    fn store8<S: Simd>(simd: S, out: &mut [Self], v: i32x8<S>);
    /// A value already clipped to the sample range.
    fn from_clipped(v: i32) -> Self;
}

impl PredictedSample for u8 {
    #[inline]
    fn store8<S: Simd>(simd: S, out: &mut [Self], v: i32x8<S>) {
        let (low, high) = simd.split_u32x8(v.bitcast());
        let words = simd.relaxed_narrow_u32x4(low, high);
        let bytes: [u8; 16] = simd.relaxed_narrow_u16x8(words, words).into();
        out[..8].copy_from_slice(&bytes[..8]); // splot-copy-ok: publish eight MHCCP samples
    }

    #[inline]
    fn from_clipped(v: i32) -> Self {
        v as u8
    }
}

impl PredictedSample for u16 {
    #[inline]
    fn store8<S: Simd>(simd: S, out: &mut [Self], v: i32x8<S>) {
        let (low, high) = simd.split_u32x8(v.bitcast());
        simd.relaxed_narrow_u32x4(low, high)
            .store_slice(&mut out[..8]);
    }

    #[inline]
    fn from_clipped(v: i32) -> Self {
        v as u16
    }
}

#[inline]
fn lanes8<L: Copy + Default>(samples: &[L], start: usize) -> [L; 8] {
    let rest = samples.get(start..).unwrap_or_default();
    rest.first_chunk::<8>()
        .copied()
        .unwrap_or_else(|| crate::sample_range::zero_padded_group::<L, 8>(rest))
}

#[inline]
fn luma_terms<S: Simd>(simd: S, bits: u32, linear: &[i16; 8], centre: &[i16; 8]) -> [i32x8<S>; 2] {
    let centre = i16x8::load_array_ref(simd, centre) >> 3;
    let (a, b) = centre.widening_mul(centre);
    let square = (simd.combine_i32x4(a, b) + (1i32 << (bits - 1))) >> bits;
    let (low, high) = simd.widen_i16x8(i16x8::load_array_ref(simd, linear) >> 3);
    [simd.combine_i32x4(low, high), square]
}

/// Multiplies fixed-point values with adaptive down-shifting to avoid overflow: the shifted terms have at most 29 bits in all, so their product is exact in `i32`.
#[must_use]
pub fn mul_fixed32_adapt(a: i32, b: i32, shift: u32) -> i32 {
    let overflow_bits = bit_width_abs(a)
        .saturating_add(bit_width_abs(b))
        .saturating_sub(29);
    let left_shift = overflow_bits / 2;
    let product = (a >> left_shift).wrapping_mul(b >> (overflow_bits - left_shift));
    let adjustment = shift.min(i32::MAX as u32) as i32 - overflow_bits as i32;
    if adjustment <= 0 {
        product
    } else if adjustment > 29 {
        0
    } else {
        let n = adjustment as u32;
        let rounded = ((product.unsigned_abs() + (1 << (n - 1))) >> n) as i32;
        if product < 0 { -rounded } else { rounded }
    }
}

fn bit_width_abs(value: i32) -> u32 {
    (u32::BITS - value.unsigned_abs().leading_zeros()).max(1)
}

fn ceil_log2_usize(value: usize) -> u32 {
    value
        .saturating_sub(1)
        .checked_ilog2()
        .map_or(0, |log| log + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::round2_i32;

    fn pat_val(st: &mut u64, pat: usize, idx: usize, max: u32) -> u32 {
        match pat {
            0 => 0,
            1 => max,
            2 => max * u32::from(idx & 1 != 0),
            _ => (crate::lcg_next(st) as u32) % (max + 1),
        }
    }

    fn q3(v: u32, st: &mut u64) -> i16 {
        (8 * v + (crate::lcg_next(st) as u32) % 8) as i16
    }

    fn spec_params(
        edges: [(&[i16], &[i16]); 2],
        chroma: &[[&[u16]; 2]],
        bd: BitDepth,
    ) -> Vec<[i32; 3]> {
        let (bits, mid) = (u32::from(bd.bits()), 1i32 << (bd.bits() - 1));
        chroma
            .iter()
            .map(|plane| {
                let (mut ata, mut rhs, mut count) = ([[0i32; 3]; 3], [0i32; 3], 0usize);
                for (edge, (lin, cen)) in edges.iter().enumerate() {
                    for (idx, (&lv, &cv)) in lin.iter().zip(*cen).enumerate() {
                        let c0 = i32::from(cv >> 3);
                        let vec = [i32::from(lv >> 3), round2_i32(c0 * c0, bits), mid];
                        for i0 in 0..3 {
                            for i1 in i0..3 {
                                ata[i0][i1] = ata[i0][i1].wrapping_add(vec[i0] * vec[i1]);
                            }
                            rhs[i0] = rhs[i0].wrapping_add(vec[i0] * i32::from(plane[edge][idx]));
                        }
                        count += 1;
                    }
                }
                if count == 0 {
                    return [0, 0, 1 << MHCCP_BITS];
                }
                let ms = MHCCP_BITS as i32 + 6 - 2 * bits as i32 - ceil_log2_usize(count) as i32;
                let sh = ms.unsigned_abs();
                let scale = |val: &mut i32| {
                    if ms > 0 {
                        *val = val.saturating_mul(1 << sh);
                    } else if ms < 0 {
                        *val >>= sh;
                    }
                };
                for (row, col) in UPPER_TRIANGLE {
                    scale(&mut ata[row][col]);
                }
                rhs.iter_mut().for_each(scale);
                solve_mhccp(ata, [rhs], bd)[0]
            })
            .collect()
    }

    fn reference_prediction(params: [i32; 3], lin: i16, cen: i16, bits: u32) -> i32 {
        let c0 = i32::from(cen >> 3);
        let vec = [
            i32::from(lin >> 3),
            round2_i32(c0 * c0, bits),
            1 << (bits - 1),
        ];
        (0..3)
            .fold(0i32, |acc, ki| {
                acc.saturating_add(mul_fixed32_adapt(params[ki], vec[ki], MHCCP_BITS))
            })
            .clamp(0, (1 << bits) - 1)
    }

    #[test]
    #[ignore = "isolated kernel timing"]
    fn kernel_timing_mhccp() {
        time_mhccp::<u8>(BitDepth::Eight);
        time_mhccp::<u16>(BitDepth::Ten);
    }

    fn time_mhccp<T: ReconSample>(depth: BitDepth) {
        use crate::kernel_timing::{
            Fixture, KernelSource, checked_case, fingerprint, selected_case,
        };
        use std::hint::black_box;
        let (policy, be) = crate::kernel_backend::policy_and_backend();
        let bits = u32::from(depth.bits());
        let max = u32::from(depth.max_sample());
        let mut seed = 0x5eed;
        let [linear, centre] = [3, 3].map(|pat| {
            (0..513)
                .map(|k| q3(pat_val(&mut seed, pat, k, max), &mut seed))
                .collect::<Vec<_>>()
        });
        let chroma: [Vec<u16>; 2] = [2, 3].map(|pat| {
            (0..129)
                .map(|k| pat_val(&mut seed, pat, k, max) as u16)
                .collect()
        });
        let fix = Fixture {
            workload_id: "",
            descriptor: "",
            input_fingerprint: 0,
            requested_policy: policy.as_str(),
            resolved_backend: be.name(),
            implementation: "",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let luma_hash = |n: usize| {
            linear[1..=n]
                .iter()
                .chain(&centre[1..=n])
                .flat_map(|x| x.to_le_bytes())
        };
        for lengths in [[4, 0], [0, 16], [7, 13], [16, 8], [32, 32], [62, 61]] {
            let [top, left] = lengths;
            let name = format!("recon/mhccp/{bits}/derive/{top}-{left}");
            let label = format!("{name}/dispatch");
            if !selected_case(&label) {
                continue;
            }
            let [xx, yy] = [&linear, &centre].map(|v| [&v[1..=top], &v[1 + top..=top + left]]);
            let edges = [0, 1].map(|i| MhccpEdge {
                linear: xx[i],
                centre: yy[i],
            });
            let planes = chroma
                .each_ref()
                .map(|p| [&p[1..=top], &p[top + 1..=top + left]]);
            let expected = spec_params(edges.map(|e| (e.linear, e.centre)), &planes, depth);
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{bits},"planes":2,"lengths":{lengths:?},"offset":1,"seed":24301}}"#
            );
            let hash = fingerprint(
                luma_hash(top + left).chain(
                    planes
                        .iter()
                        .flatten()
                        .flat_map(|p| p.iter().flat_map(|x| x.to_le_bytes())),
                ),
            );
            checked_case(
                &label,
                &Fixture {
                    workload_id: &name,
                    descriptor: &desc,
                    input_fingerprint: hash,
                    implementation: "mhccp.derive",
                    ..fix
                },
                &mut (),
                |()| derive_mhccp_params_with(be, black_box(edges), black_box(planes), depth),
                |(), actual| assert_eq!(actual.as_slice(), expected),
            );
        }
        let narrow = [70_000, -3_000, 40_000];
        let wide = [1 << 22, -(1 << 21), 1 << 20];
        for (width, height) in [(4, 4), (4, 8), (8, 4), (16, 8), (32, 16)] {
            let n = width * height;
            let (lin, cen) = (&linear[1..=n], &centre[1..=n]);
            for (mode, first) in [("narrow", narrow), ("wide", wide)] {
                let params = [first, [-262_143, 262_143, -1]];
                let [one, two] = params.map(|v| MhccpPredictor::new(v, depth));
                for count in [1, 2] {
                    let name =
                        format!("recon/mhccp/{bits}/predict/{width}x{height}/{mode}/{count}");
                    let label = format!("{name}/dispatch");
                    if !selected_case(&label) {
                        continue;
                    }
                    let strides = [width + 3, width + 1];
                    let desc = format!(
                        r#"{{"version":1,"parity":true,"bit_depth":{bits},"planes":{count},"shape":[{width},{height}],"strides":{:?},"offset":1,"seed":24301,"params":{:?},"guard":165,"pixels_per_call":{}}}"#,
                        &strides[..count],
                        &params[..count],
                        n * count
                    );
                    let hash = fingerprint(
                        luma_hash(n).chain(
                            params[..count]
                                .iter()
                                .flatten()
                                .flat_map(|x| x.to_le_bytes()),
                        ),
                    );
                    let guard = T::try_from_u16(165).unwrap();
                    let mut out = strides.map(|st| vec![guard; 2 + (height - 1) * st + width]);
                    checked_case(
                        &label,
                        &Fixture {
                            workload_id: &name,
                            descriptor: &desc,
                            input_fingerprint: hash,
                            implementation: "mhccp.predict",
                            ..fix
                        },
                        &mut out,
                        |[a, b]| {
                            let (lin, cen) = (black_box(lin), black_box(cen));
                            let (la, lb) = (a.len() - 1, b.len() - 1);
                            if count == 1 {
                                one.predict_block_with(
                                    be,
                                    lin,
                                    cen,
                                    width,
                                    &mut a[1..la],
                                    strides[0],
                                )
                            } else {
                                MhccpPredictor::predict_planes_with(
                                    be,
                                    [&one, &two],
                                    lin,
                                    cen,
                                    width,
                                    [(&mut a[1..la], strides[0]), (&mut b[1..lb], strides[1])],
                                )
                            }
                        },
                        |actual, ok| {
                            assert!(ok);
                            for (i, buf) in actual.iter().enumerate() {
                                let mut expected = vec![165; buf.len()];
                                if i < count {
                                    for at in 0..n {
                                        expected[1 + (at / width) * strides[i] + at % width] =
                                            reference_prediction(params[i], lin[at], cen[at], bits)
                                                as u16;
                                    }
                                }
                                assert!(
                                    buf.iter().map(|v| v.to_u16()).eq(expected),
                                    "{label}, plane {i}"
                                );
                            }
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn derivation_prediction_and_validation_match_oracle() {
        let backend = crate::test_backend();
        let (luma, chroma) = ([1023 * 8; 62], [1023; 62]);
        let edges = [
            MhccpEdge {
                linear: &luma,
                centre: &luma,
            },
            MhccpEdge {
                linear: &luma[..61],
                centre: &luma[..61],
            },
        ];
        assert_eq!(
            derive_mhccp_params_with(backend, edges, [[&chroma, &chroma]], BitDepth::Ten),
            [[-162, 64_418, 2_689]]
        );
        assert_eq!(
            derive_mhccp_params_with(
                backend,
                [MhccpEdge::default(); 2],
                [[&[], &[]]],
                BitDepth::Eight
            ),
            [[0, 0, 1 << MHCCP_BITS]]
        );
        let (mut st, mut wide_hits) = (0x5eed, 0usize);
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let (bits, max) = (u32::from(bd.bits()), u32::from(bd.max_sample()));
            for round in 0..64 {
                let lens = [round % 25, (round * 7) % 25];
                let luma: [[Vec<i16>; 2]; 2] = core::array::from_fn(|ed| {
                    core::array::from_fn(|ch| {
                        (0..lens[ed] + (round + ch) % 2 * 3)
                            .map(|idx| q3(pat_val(&mut st, round % 4, idx, max), &mut st))
                            .collect()
                    })
                });
                let ch: [[Vec<u16>; 2]; 2] = core::array::from_fn(|_| {
                    core::array::from_fn(|ed| {
                        (0..lens[ed] + 3)
                            .map(|idx| pat_val(&mut st, round % 4, idx, max) as u16)
                            .collect()
                    })
                });
                let edges = [0, 1].map(|ed| MhccpEdge {
                    linear: &luma[ed][0],
                    centre: &luma[ed][1],
                });
                let planes = ch.each_ref().map(|p| [p[0].as_slice(), p[1].as_slice()]);
                assert_eq!(
                    derive_mhccp_params_with(backend, edges, planes, bd).as_slice(),
                    spec_params(
                        [0, 1].map(|ed| (luma[ed][0].as_slice(), luma[ed][1].as_slice())),
                        &planes,
                        bd
                    )
                );
            }
            for params in [
                [70_000, -3_000, 40_000],
                [-262_143, 262_143, -1],
                [1 << 22, -(1 << 21), 1 << 20],
                [i32::MIN, i32::MAX, 1 << 16],
            ] {
                let pred = MhccpPredictor::new(params, bd);
                let other = MhccpPredictor::new([params[1], params[0], params[2] / 2], bd);
                wide_hits += usize::from(!pred.narrow);
                for (bw, bh) in [(4, 4), (4, 8), (8, 4), (16, 8), (32, 8)] {
                    let (len, stride) = (bw * bh, bw + 3);
                    for pat in 0..4 {
                        let [lin, cen] = [pat, (pat + 1) % 4].map(|pt| {
                            (0..len)
                                .map(|idx| q3(pat_val(&mut st, pt, idx, max), &mut st))
                                .collect::<Vec<_>>()
                        });
                        let (mut out, mut out8, mut first, mut second, mut alone) = (
                            vec![0u16; (bh - 1) * stride + bw],
                            vec![0u8; (bh - 1) * stride + bw],
                            vec![0u16; (bh - 1) * stride + bw],
                            vec![0u16; 2 * len],
                            vec![0u16; 2 * len],
                        );
                        assert!(pred.predict_block_with(backend, &lin, &cen, bw, &mut out, stride));
                        if bits == 8 {
                            assert!(
                                pred.predict_block_with(backend, &lin, &cen, bw, &mut out8, stride)
                            );
                        }
                        assert!(MhccpPredictor::predict_planes_with(
                            backend,
                            [&pred, &other],
                            &lin,
                            &cen,
                            bw,
                            [(&mut first, stride), (&mut second, 2 * bw)]
                        ));
                        assert!(other.predict_block_with(
                            backend,
                            &lin,
                            &cen,
                            bw,
                            &mut alone,
                            2 * bw
                        ));
                        assert_eq!((&first, &second), (&out, &alone));
                        for idx in 0..len {
                            let exp = reference_prediction(params, lin[idx], cen[idx], bits);
                            let at = (idx / bw) * stride + idx % bw;
                            assert_eq!(i32::from(out[at]), exp);
                            if bits == 8 {
                                assert_eq!(i32::from(out8[at]), exp);
                            }
                        }
                    }
                }
            }
        }
        assert!(wide_hits >= 4);
        let pred = MhccpPredictor::new([0, 0, 1 << MHCCP_BITS], BitDepth::Eight);
        let (luma, mut out) = ([0i16; 64], [0u8; 64]);
        for (l, r, bw, olen, st_w) in [
            (12, 12, 4, 64, 4),
            (24, 24, 12, 64, 12),
            (15, 16, 4, 64, 4),
            (32, 32, 8, 31, 8),
            (32, 32, 8, 64, 7),
            (16, 16, 4, 64, 0),
            (16, 16, 8, 64, usize::MAX),
        ] {
            assert!(!pred.predict_block_with(
                backend,
                &luma[..l],
                &luma[..r],
                bw,
                &mut out[..olen],
                st_w
            ));
        }
        let mut other = [0; 64];
        assert!(!MhccpPredictor::predict_planes_with(
            backend,
            [&pred; 2],
            &luma,
            &luma,
            8,
            [(&mut out, 8), (&mut other, 7)]
        ));
        assert_eq!(other, [0; 64]);
        assert_eq!(out, [0; 64]);
        assert!(pred.predict_block_with(backend, &luma, &luma[..8], 8, &mut out, 0));
        assert_eq!(&out[..8], &[128; 8]);
        assert_eq!(&out[8..], &[0; 56]);
    }
}
