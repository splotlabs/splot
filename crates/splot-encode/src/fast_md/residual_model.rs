// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast transform-type and secondary-transform model ranking helpers.

use std::sync::OnceLock;

use fearless_simd::{
    Simd, SimdBase as _, SimdInt as _, SimdMask as _, SimdNarrow as _, i8x16, i8x32, i32x4, i32x8,
    mask32x8, u8x16, u8x32, u32x8,
};
use splot_core::simd::SimdBackend;
use splot_core::tile::InlineVec;
use splot_recon::{
    BitDepth, InverseTransform1dType, InverseTransform2dDim, TransformClass, TransformPass,
    get_transform_1d_type, inverse_transform_1d, tx_class,
};

use super::first_pass::{LEVEL_COST, coefficient_cost};
use super::*;
use crate::encoder_syntax::{ParityHiding, coefficient_scan, tx_log2};
use crate::intra_frame::PrimaryBlock;
use crate::kernels::ist::{self, Corner, IstScoreParams};
use crate::kernels::rdoq::{FscCosts, fsc_rate_q8};
use crate::kernels::{ForwardTransform2d, Quantizer};
use crate::rd::coeff_rate::ProxyCoeffTables;
use crate::rd::symbol_cost;
use crate::tx_choice::{self, IST_KERNELS, RANKED_IST_SETS, is_protected_tx};

/// The price of a luma type other than `DCT_DCT` in 1/256 bit. Preset 10 gives
/// the same rate within 0.1% for each value from 0 to 2048 (two clips).
const TYPE_COST: f32 = 1024.0;
/// The price of a `DCT_DCT` that is taken without a look at the other types: a
/// transform keeps the energy, so another type can only save levels, and a block
/// of ten levels has few to save. At one level the choice is exact.
const DCT_COST: f32 = TYPE_COST + 10.0 * LEVEL_COST as f32;

/// `(min_eig, max_eig, mean_eig)` of normalized 1D inverse transform Gram matrices `B^T B / 2^(12 + log2n)`.
type EigBounds = (f64, f64, f64);

const KERNEL_KINDS: [InverseTransform2dDim; 6] = [
    InverseTransform2dDim::Identity,
    InverseTransform2dDim::Kernel(InverseTransform1dType::Dct),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Fdst),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Ddtx),
    InverseTransform2dDim::Kernel(InverseTransform1dType::Fddt),
];

fn eig_bounds_for_1d(kind: InverseTransform2dDim, log2n: u32) -> EigBounds {
    static TABLE: OnceLock<[EigBounds; 24]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut out = [(1.0, 1.0, 1.0); 24];
        for (k_idx, &kind) in KERNEL_KINDS.iter().enumerate() {
            for log2n in 2..=5u32 {
                let size = 1usize << log2n;
                let denom = f64::from(1u32 << (12 + log2n));
                let mut bounds = (1.0, 1.0, 1.0);
                if matches!(kind, InverseTransform2dDim::Identity) {
                    let s = match log2n {
                        2 => 128.0_f64,
                        3 => 181.0_f64,
                        4 => 256.0_f64,
                        _ => 362.0_f64,
                    };
                    let eig = (s * s) / denom;
                    bounds = (eig, eig, eig);
                } else if let InverseTransform2dDim::Kernel(k1d) = kind {
                    let mut basis = vec![0.0f64; size * size];
                    let mut unit = [0i32; 32];
                    let mut row = [0i32; 32];
                    for j in 0..size {
                        unit[j] = 1;
                        let _ = inverse_transform_1d(
                            &unit[..size],
                            k1d,
                            0,
                            false,
                            BitDepth::Eight,
                            &mut row[..size],
                        );
                        unit[j] = 0;
                        for i in 0..size {
                            basis[j * size + i] = f64::from(row[i]);
                        }
                    }
                    let mut gram = vec![0.0f64; size * size];
                    for p in 0..size {
                        for q in p..size {
                            let dot: f64 = (0..size)
                                .map(|i| basis[p * size + i] * basis[q * size + i])
                                .sum();
                            let v = dot / denom;
                            gram[p * size + q] = v;
                            gram[q * size + p] = v;
                        }
                    }
                    for _ in 0..12 {
                        for p in 0..size {
                            for q in p + 1..size {
                                let apq = gram[p * size + q];
                                if apq.abs() < 1e-13 {
                                    continue;
                                }
                                let tau = (gram[q * size + q] - gram[p * size + p]) / (2.0 * apq);
                                let tangent = if tau >= 0.0 {
                                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                                } else {
                                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                                };
                                let cosine = 1.0 / (1.0 + tangent * tangent).sqrt();
                                let sine = tangent * cosine;
                                let (app, aqq) = (gram[p * size + p], gram[q * size + q]);
                                gram[p * size + p] = app - tangent * apq;
                                gram[q * size + q] = aqq + tangent * apq;
                                gram[p * size + q] = 0.0;
                                gram[q * size + p] = 0.0;
                                for r in 0..size {
                                    if r != p && r != q {
                                        let (arp, arq) = (gram[r * size + p], gram[r * size + q]);
                                        gram[r * size + p] = cosine * arp - sine * arq;
                                        gram[p * size + r] = gram[r * size + p];
                                        gram[r * size + q] = sine * arp + cosine * arq;
                                        gram[q * size + r] = gram[r * size + q];
                                    }
                                }
                            }
                        }
                    }
                    let (mut mn, mut mx, mut sum) = (f64::INFINITY, 0.0f64, 0.0f64);
                    for i in 0..size {
                        let ev = gram[i * size + i].max(0.0);
                        mn = mn.min(ev);
                        mx = mx.max(ev);
                        sum += ev;
                    }
                    bounds = (mn, mx, sum / size as f64);
                }
                out[k_idx * 4 + (log2n as usize - 2)] = bounds;
            }
        }
        out
    });
    let k_idx = KERNEL_KINDS.iter().position(|&k| k == kind).unwrap_or(1);
    let sz_idx = (log2n.clamp(2, 5) - 2) as usize;
    table[k_idx * 4 + sz_idx]
}

pub(crate) fn kernel_gain_bounds(
    tx_type: TxType,
    log2_w: u32,
    log2_h: u32,
    use_ddt: bool,
) -> EigBounds {
    let lw = log2_w.min(5);
    let lh = log2_h.min(5);
    let row = get_transform_1d_type(tx_type as usize, TransformPass::Row, 1 << lw, use_ddt)
        .unwrap_or(InverseTransform2dDim::Kernel(InverseTransform1dType::Dct));
    let col = get_transform_1d_type(tx_type as usize, TransformPass::Col, 1 << lh, use_ddt)
        .unwrap_or(InverseTransform2dDim::Kernel(InverseTransform1dType::Dct));
    let (r_min, r_max, r_mean) = eig_bounds_for_1d(row, lw);
    let (c_min, c_max, c_mean) = eig_bounds_for_1d(col, lh);
    let rect = if log2_w.abs_diff(log2_h) % 2 == 1 {
        let r = 2896.0_f64 / 4096.0_f64;
        2.0 * r * r
    } else {
        1.0
    };
    (
        r_min * c_min * rect,
        r_max * c_max * rect,
        r_mean * c_mean * rect,
    )
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn is_near_binary_or_sparse_simd<S: Simd>(simd: S, residual: &[i32]) -> bool {
    let zero = i32x8::splat(simd, 0);
    let mut nz_acc = u32x8::splat(simd, 0);
    let mut distinct = [0i32; 3];
    let mut count = 0usize;
    let mut overflow = false;
    let (chunks, rem) = residual.as_chunks::<8>();
    for chunk in chunks {
        let v = i32x8::load_array_ref(simd, chunk);
        nz_acc -= v.simd_ne(zero).to_vector().cast_unsigned();
        if !overflow {
            let mut seen = mask32x8::from_bitmask(simd, 0);
            for &d in &distinct[..count] {
                seen |= v.simd_eq(d);
            }
            let mut missing = !(seen.to_bitmask() as u8);
            while missing != 0 {
                if count == 3 {
                    overflow = true;
                    break;
                }
                let next = v[missing.trailing_zeros() as usize];
                distinct[count] = next;
                count += 1;
                missing &= !(v.simd_eq(next).to_bitmask() as u8);
            }
        }
    }
    let mut nonzero = nz_acc.reduce_sum() as usize;
    for &v in rem {
        if v != 0 {
            nonzero += 1;
        }
        if !overflow && !distinct[..count].contains(&v) {
            if count == 3 {
                overflow = true;
            } else {
                distinct[count] = v;
                count += 1;
            }
        }
    }
    !overflow || nonzero * 8 <= residual.len()
}

fn is_near_binary_or_sparse(backend: SimdBackend, residual: &[i32]) -> bool {
    crate::kernels::encode_simd!(Some(backend), simd => is_near_binary_or_sparse_simd(simd, residual))
}

const PROXY_GRID_SIDE: usize = 34;

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn proxy_tiers_simd<S: Simd>(
    simd: S,
    w_stride: usize,
    h_limit: usize,
    levels: &[i32],
    tiers: &mut [u8; 1024],
) {
    if !matches!(w_stride, 4 | 8 | 16 | 32) || h_limit > 32 || levels.len() < w_stride * h_limit {
        return;
    }
    let stride = w_stride + 2;
    let mut grid = [0u8; PROXY_GRID_SIDE * PROXY_GRID_SIDE];
    let used = &levels[..w_stride * h_limit];
    if w_stride == 4 {
        let cap = u8x16::splat(simd, 3);
        for (group, src) in used.as_chunks::<16>().0.iter().enumerate() {
            let load = |i: usize| i32x4::from_slice(simd, &src[i * 4..i * 4 + 4]);
            let lo = load(0).saturating_narrow(load(1));
            let hi = load(2).saturating_narrow(load(3));
            let packed: [u8; 16] = lo.saturating_narrow(hi).unsigned_abs().min(cap).into();
            for k in 0..4 {
                let r = group * 4 + k;
                grid[r * stride..r * stride + 4].copy_from_slice(&packed[k * 4..k * 4 + 4]);
            }
        }
    } else {
        let cap = u8x32::splat(simd, 3);
        let rows_per_pack = 32 / w_stride;
        for (group, src) in used.as_chunks::<32>().0.iter().enumerate() {
            let load = |i: usize| i32x8::from_slice(simd, &src[i * 8..i * 8 + 8]);
            let lo = load(0).saturating_narrow(load(1));
            let hi = load(2).saturating_narrow(load(3));
            let packed: [u8; 32] = lo.saturating_narrow(hi).unsigned_abs().min(cap).into();
            for k in 0..rows_per_pack {
                let r = group * rows_per_pack + k;
                let off = k * w_stride;
                grid[r * stride..r * stride + w_stride]
                    .copy_from_slice(&packed[off..off + w_stride]);
            }
        }
    }
    if w_stride == 32 {
        let zero = i8x32::splat(simd, 0);
        let six = i8x32::splat(simd, 6);
        for r in 0..h_limit {
            let r0 = r * stride;
            let r1 = r0 + stride;
            let r2 = r1 + stride;
            let m = u8x32::from_slice(simd, &grid[r0 + 1..r0 + 33])
                + u8x32::from_slice(simd, &grid[r0 + 2..r0 + 34])
                + u8x32::from_slice(simd, &grid[r1..r1 + 32])
                + u8x32::from_slice(simd, &grid[r1 + 1..r1 + 33])
                + u8x32::from_slice(simd, &grid[r2..r2 + 32]);
            let ms = m.cast_signed();
            let t = ((zero - ms.simd_gt(zero).to_vector()) - ms.simd_gt(six).to_vector())
                .cast_unsigned();
            t.store_slice(&mut tiers[r * 32..r * 32 + 32]);
        }
    } else {
        let zero = i8x16::splat(simd, 0);
        let six = i8x16::splat(simd, 6);
        for r in 0..h_limit {
            let r0 = r * stride;
            let r1 = r0 + stride;
            let r2 = r1 + stride;
            let m = u8x16::from_slice(simd, &grid[r0 + 1..r0 + 17])
                + u8x16::from_slice(simd, &grid[r0 + 2..r0 + 18])
                + u8x16::from_slice(simd, &grid[r1..r1 + 16])
                + u8x16::from_slice(simd, &grid[r1 + 1..r1 + 17])
                + u8x16::from_slice(simd, &grid[r2..r2 + 16]);
            let ms = m.cast_signed();
            let t: [u8; 16] = ((zero - ms.simd_gt(zero).to_vector()) - ms.simd_gt(six).to_vector())
                .cast_unsigned()
                .into();
            tiers[r * w_stride..r * w_stride + w_stride].copy_from_slice(&t[..w_stride]);
        }
    }
}

fn proxy_tiers(
    backend: SimdBackend,
    w_stride: usize,
    h_limit: usize,
    levels: &[i32],
    tiers: &mut [u8; 1024],
) {
    crate::kernels::encode_simd!(Some(backend), simd => {
        proxy_tiers_simd(simd, w_stride, h_limit, levels, tiers);
    });
}

fn proxy_tier_at(
    levels: &[i32],
    w_stride: usize,
    h_limit: usize,
    pos: usize,
    row: usize,
    col: usize,
) -> usize {
    let mag = |i: usize| levels[i].unsigned_abs().min(3);
    let right = if col + 1 < w_stride { mag(pos + 1) } else { 0 };
    let down = if row + 1 < h_limit {
        mag(pos + w_stride)
    } else {
        0
    };
    let diag_nb = if col + 1 < w_stride && row + 1 < h_limit {
        mag(pos + w_stride + 1)
    } else {
        0
    };
    let right2 = if col + 2 < w_stride { mag(pos + 2) } else { 0 };
    let down2 = if row + 2 < h_limit {
        mag(pos + (w_stride << 1))
    } else {
        0
    };
    let local_mag = right + down + diag_nb + right2 + down2;
    if local_mag == 0 {
        0
    } else if local_mag <= 6 {
        1
    } else {
        2
    }
}

/// Secondary transforms with their RD gain over header cost (`G_IST` in 1/256-bit `q8` units).
pub(crate) type IstCandidates = InlineVec<(i64, Ist), IST_KERNELS>;

pub(crate) fn ist_outer_corner_pruned(
    (energy, corner_energy, best_cost): (u64, u64, u128),
    (tx_type, log2_w, log2_h, dq_no_tcq): (TxType, u32, u32, u32),
    (lambda, min_floor_bits): (Lambda, u32),
) -> bool {
    let (min_gain, max_gain, _) = kernel_gain_bounds(tx_type, log2_w, log2_h, false);
    let ratio_q16 = ((min_gain / max_gain) * 65_536.0).floor().max(0.0) as u64;
    let min_gain_q16 = (min_gain * 65_536.0).floor().max(0.0) as u64;
    let scaled_energy = (u128::from(energy) * u128::from(ratio_q16)) >> 16;
    let dq = u128::from(dq_no_tcq);
    let corner_sse_ub =
        (u128::from(corner_energy) * dq * dq * u128::from(min_gain_q16)) >> (6 + 16);
    let leak_round = energy / 64 + (1 << (log2_w + log2_h)) / 4 + 8;
    let e_outer_lb = u64::try_from(scaled_energy.saturating_sub(corner_sse_ub))
        .unwrap_or(u64::MAX)
        .saturating_sub(leak_round)
        * 7
        / 8;
    RdCost {
        distortion: e_outer_lb,
        rate: Bits(u64::from(min_floor_bits)),
    }
    .cost(lambda)
        >= best_cost
}

enum TypeCostTable {
    Intra([u32; 16]),
    Inter([[u32; 16]; 3]),
}

impl TypeCostTable {
    fn base_cost(&self, tx_type: TxType) -> u32 {
        let idx = tx_type as usize;
        let v = match self {
            Self::Intra(c) => c[idx],
            Self::Inter(c) => c[0][idx],
        };
        if v == u32::MAX { 0 } else { v }
    }
}

struct ProxyContext<'a> {
    log2_w: u32,
    log2_h: u32,
    eob_multisize: u32,
    fsc_costs: Option<&'a FscCosts>,
    use_ddt: bool,
    tcq_frame: bool,
    allow_all_zero: bool,
    skip_zero_bits: u64,
    skip_nonzero_bits: u64,
    eob_pt_costs: [u64; 8],
    eob_extra_costs: [u64; 2],
    tables: &'a ProxyCoeffTables,
    type_costs: Option<&'a TypeCostTable>,
}

struct ProxySetup {
    log2_w: u32,
    log2_h: u32,
    eob_multisize: u32,
    fsc_costs: Option<FscCosts>,
    use_ddt: bool,
    skip_zero_bits: u64,
    skip_nonzero_bits: u64,
    eob_pt_costs: [u64; 8],
    eob_extra_costs: [u64; 2],
    tables: ProxyCoeffTables,
    type_costs: Option<TypeCostTable>,
}

impl ProxySetup {
    fn context(&self, tcq_frame: bool, allow_all_zero: bool) -> ProxyContext<'_> {
        ProxyContext {
            log2_w: self.log2_w,
            log2_h: self.log2_h,
            eob_multisize: self.eob_multisize,
            fsc_costs: self.fsc_costs.as_ref(),
            use_ddt: self.use_ddt,
            tcq_frame,
            allow_all_zero,
            skip_zero_bits: self.skip_zero_bits,
            skip_nonzero_bits: self.skip_nonzero_bits,
            eob_pt_costs: self.eob_pt_costs,
            eob_extra_costs: self.eob_extra_costs,
            tables: &self.tables,
            type_costs: self.type_costs.as_ref(),
        }
    }
}

fn eob_rate_q8(ctx: &ProxyContext<'_>, eob_nz: usize) -> u64 {
    let eob_pt = if eob_nz <= 2 {
        eob_nz
    } else {
        (eob_nz - 1).ilog2() as usize + 2
    };
    let sym = (eob_pt - 1).min(7);
    let mut eob_bits = ctx.skip_nonzero_bits + ctx.eob_pt_costs[sym];
    if ctx.eob_multisize >= 4 && sym == 7 {
        eob_bits += if ctx.eob_multisize == 4 { 256 } else { 512 };
    }
    if eob_pt >= 3 {
        let offset = eob_nz - ((1 << (eob_pt - 2)) + 1);
        let high = eob_pt - 3;
        eob_bits += ctx.eob_extra_costs[(offset >> high) & 1] + (u64::from(high as u32) << 8);
    }
    eob_bits
}

impl SourceResidualCoder<'_> {
    /// The luma type of `types` whose coefficients of the started
    /// block `tx` cost least by [`coefficient_cost`]. The block keeps them.
    pub(crate) fn cheapest_type(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
    ) -> core::result::Result<TxType, TileWriterError> {
        let mut buffers = self.block.take().unwrap_or_default();
        let mut spare = core::mem::take(&mut self.scratch[1]);
        let found = self.cheapest(syntax, tx, types, (&mut buffers.0, &mut spare));
        self.scratch[1] = spare;
        self.block = Some(buffers);
        found
    }

    fn cheapest(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        (block, coeffs): (&mut PrimaryBlock, &mut Vec<i32>),
    ) -> core::result::Result<TxType, TileWriterError> {
        let first = types.first().copied().unwrap_or(TxType::DctDct);
        let mut best = (f32::INFINITY, first);
        if block.empty {
            return Ok(first);
        }
        let size = tx_log2(tx.tx_size)?;
        let backend = syntax.samples.backend();
        for &tx_type in types {
            #[cfg(test)]
            tx_choice::record_tx_evals(1);
            let tx = TransformBlock { tx_type, ..*tx };
            let mut made = None;
            let (_, forward) = self.forward_residual(
                &tx,
                syntax,
                false,
                Some(&block.residual),
                coeffs,
                &mut made,
            )?;
            let len = forward.coeff_width() * forward.coeff_height();
            let mut cost = coefficient_cost(backend, &coeffs[..len], self.lambda, size)[0];
            if tx_type != TxType::DctDct {
                cost += TYPE_COST;
            }
            if cost < best.0 {
                best = (cost, tx_type);
                core::mem::swap(&mut block.coeffs, coeffs);
                (block.kind, block.transform) = (Some((tx_type, false)), made);
            }
            if tx_type == TxType::DctDct && cost <= DCT_COST {
                break;
            }
        }
        Ok(best.1)
    }

    /// The offered luma `types` of `tx`: the `keep` with the lowest
    /// [`Self::proxy_model_cost`] (protected types first, then sorted by proxy cost),
    /// then the others in symbol order, along with per-`TxType` proxy costs.
    pub(crate) fn model_order_with_costs(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        keep: usize,
        eob_skip: u8,
    ) -> core::result::Result<(splot_core::tile::InlineVec<TxType, 16>, [u128; 16]), TileWriterError>
    {
        #[cfg(test)]
        tx_choice::record_tx_evals(types.len());
        let mut ranked = self.model_ranking_for(syntax, tx, types, eob_skip)?;
        let mut costs = [u128::MAX; 16];
        for &(cost, index) in &ranked {
            costs[types[index] as usize] = cost;
        }
        if keep >= 2 && keep < ranked.len() && !syntax.leaf_is_inter() && syntax.intra_ist_enabled()
        {
            promote_adst_adst(&mut ranked, types, keep, syntax, eob_skip);
        }
        let (best, rest) = ranked.split_at_mut(keep);
        crate::sort_small_by(best, |&(c_a, i_a), &(c_b, i_b)| {
            let p_a = is_protected_tx(syntax, types[i_a], eob_skip);
            let p_b = is_protected_tx(syntax, types[i_b], eob_skip);
            match (p_a, p_b) {
                (true, true) => i_a < i_b,
                (true, false) => true,
                (false, true) => false,
                (false, false) => (c_a, i_a) < (c_b, i_b),
            }
        });
        crate::sort_small_by_key(rest, |&(_, index)| index);
        let mut ordered = splot_core::tile::InlineVec::empty(TxType::DctDct);
        for &(_, index) in &ranked {
            ordered
                .push(types[index])
                .ok_or(TileWriterError::Shape("more luma transform types than 16"))?;
        }
        Ok((ordered, costs))
    }

    #[cfg(test)]
    pub(crate) fn model_ranking(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
    ) -> core::result::Result<splot_core::tile::InlineVec<(u128, usize), 16>, TileWriterError> {
        self.model_ranking_for(syntax, tx, types, self.preset.tx_eob_skip)
    }

    fn build_proxy_setup(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        check_fsc: bool,
    ) -> core::result::Result<ProxySetup, TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let is_inter = syntax.leaf_is_inter();
        let idtx_tx = TransformBlock {
            tx_type: TxType::Idtx,
            ..*tx
        };
        let fsc_costs = if check_fsc && syntax.uses_fsc(&idtx_tx) {
            Some(CdfCoeffRates::new(syntax, &idtx_tx, &mut self.rates.0).fsc()?)
        } else {
            None
        };
        let use_ddt = syntax.uses_ddt();
        let type_costs = if !self.lossless && (fsc_costs.is_none() || is_inter) {
            if is_inter {
                Some(TypeCostTable::Inter(
                    syntax.cached_inter_tx_type_costs(tx, &mut self.rates.0)?,
                ))
            } else {
                Some(TypeCostTable::Intra(
                    syntax.cached_intra_tx_type_costs(tx, &mut self.rates.0)?,
                ))
            }
        } else {
            None
        };
        let skip_row = syntax.txb_skip_cdf(tx, false)?;
        let skip_zero_bits = symbol_cost(skip_row, 1).0;
        let skip_nonzero_bits = symbol_cost(skip_row, 0).0;
        let eob_pt_row = syntax.eob_pt_cdf(tx.plane, tx.tx_size)?;
        let mut eob_pt_costs = [0u64; 8];
        for (i, slot) in eob_pt_costs.iter_mut().enumerate() {
            if i + 1 < eob_pt_row.len() {
                *slot = symbol_cost(eob_pt_row, i).0;
            }
        }
        let eob_extra_row = syntax.eob_extra_cdf()?;
        let eob_extra_costs = [
            symbol_cost(eob_extra_row, 0).0,
            symbol_cost(eob_extra_row, 1).0,
        ];
        let eob_multisize = log2_w.min(5) + log2_h.min(5) - 4;
        let tables = {
            let mut coeff_rates = CdfCoeffRates::new(syntax, tx, &mut self.rates.0);
            coeff_rates.proxy_coeff_tables()
        };
        Ok(ProxySetup {
            log2_w,
            log2_h,
            eob_multisize,
            fsc_costs,
            use_ddt,
            skip_zero_bits,
            skip_nonzero_bits,
            eob_pt_costs,
            eob_extra_costs,
            tables,
            type_costs,
        })
    }

    /// Analytical Level-0 RD proxy for an intra `LeafChoice` (`FSC` vs `DCT_DCT`)
    /// across its planned luma blocks, in the same sample Q24 unit as [`RdCost::cost`].
    pub(crate) fn fsc_proxy_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        choice: crate::tile_writer::LeafChoice,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let modes = choice.intra_modes();
        if let Some(palette) = modes.palette.as_ref() {
            syntax.set_palette_map(self.palette.map(&syntax.samples, leaf, palette)?);
        }
        let blocks = syntax.plan_leaf_partitioned(leaf, modes, choice.tx_partition)?;
        let Some(first) = blocks.iter().find(|t| t.plane == 0).copied() else {
            return Ok(None);
        };
        let mut hdr_sink = crate::rd::coeff_rate::RateSink::frozen();
        if syntax
            .write_luma_intra_modes(leaf, modes, &mut hdr_sink)
            .is_err()
        {
            return Ok(None);
        }
        let (log2_w, log2_h) = tx_log2(first.tx_size)?;
        let dq = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let dq_sq_4 = 4 * u128::from(dq) * u128::from(dq);
        let lambda_q8 = self.coeff_lambda_q8(&first)?;
        let hdr_rd = u128::from(lambda_q8) * u128::from(hdr_sink.bits.0) * dq_sq_4;

        let setup = self.build_proxy_setup(syntax, &first, modes.fsc)?;
        syntax.set_scalar_trial(true);
        let mut total_rd = Some(hdr_rd);
        for (idx, &tx) in blocks.iter().enumerate() {
            if tx.plane != 0 {
                continue;
            }
            syntax.predict(idx)?;
            self.start_block(syntax, &tx)?;
            let tx_type = if modes.fsc
                && syntax.uses_fsc(&TransformBlock {
                    tx_type: TxType::Idtx,
                    ..tx
                }) {
                TxType::Idtx
            } else {
                TxType::DctDct
            };
            let tx = TransformBlock { tx_type, ..tx };
            let block_setup = (tx.tx_size != first.tx_size)
                .then(|| self.build_proxy_setup(syntax, &tx, modes.fsc))
                .transpose()?;
            let block_ctx = block_setup
                .as_ref()
                .map_or_else(|| setup.context(false, true), |s| s.context(false, true));
            let mut buffers = self.block.take().unwrap_or_default();
            let rd = self.proxy_model_cost(syntax, &tx, &mut buffers, &block_ctx);
            self.block = Some(buffers);
            let Some(rd) = rd? else {
                total_rd = None;
                break;
            };
            total_rd = total_rd.map(|sum| sum.saturating_add(rd));
        }
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        Ok(total_rd)
    }

    fn model_ranking_for(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        eob_skip: u8,
    ) -> core::result::Result<splot_core::tile::InlineVec<(u128, usize), 16>, TileWriterError> {
        let mut ranked = splot_core::tile::InlineVec::empty((0u128, 0usize));
        if types.is_empty() {
            return Ok(ranked);
        }
        let is_inter = syntax.leaf_is_inter();
        let tcq_frame = syntax.tcq_enabled() && !self.candidate && !self.trial;
        let setup = self.build_proxy_setup(syntax, tx, types.contains(&TxType::Idtx))?;
        let mut buffers = self.block.take().unwrap_or_default();
        let keep_mask = if is_inter && types.len() >= 8 && setup.log2_w <= 4 && setup.log2_h <= 4 {
            self.separable_pre_prune(
                syntax,
                tx,
                types,
                &mut buffers,
                (
                    eob_skip,
                    tcq_frame,
                    setup.use_ddt,
                    setup.type_costs.as_ref(),
                ),
            )?
        } else {
            u16::MAX
        };
        syntax.set_scalar_trial(true);
        let ctx = setup.context(tcq_frame, false);
        let found = types
            .iter()
            .enumerate()
            .rev()
            .try_for_each(|(index, &tx_type)| {
                let cost = if (keep_mask >> index) & 1 != 0 {
                    let tx = TransformBlock { tx_type, ..*tx };
                    self.proxy_model_cost(syntax, &tx, &mut buffers, &ctx)?
                } else {
                    None
                };
                ranked
                    .push((cost.unwrap_or(u128::MAX), index))
                    .ok_or(TileWriterError::Shape("more luma transform types than 16"))
            });
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        self.block = Some(buffers);
        found?;
        crate::sort_small(&mut ranked);
        if is_inter && ranked.len() >= 3 && ranked[0].0 < u128::MAX {
            let first_class = tx_class(types[ranked[0].1] as usize);
            if tx_class(types[ranked[1].1] as usize) == first_class
                && let Some(swap_idx) = (2..ranked.len()).find(|&k| {
                    ranked[k].0 < u128::MAX
                        && tx_class(types[ranked[k].1] as usize) != first_class
                        && ranked[k].0.saturating_mul(100) <= ranked[1].0.saturating_mul(103)
                })
            {
                ranked[1..=swap_idx].rotate_right(1);
            }
        }
        Ok(ranked)
    }

    fn separable_pre_prune(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        (block, [_, work]): &mut (PrimaryBlock, [Vec<i32>; 2]),
        (eob_skip, tcq_frame, use_ddt, type_costs): (u8, bool, bool, Option<&TypeCostTable>),
    ) -> core::result::Result<u16, TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let area = 1usize << (log2_w + log2_h);
        if work.len() < area {
            work.resize(area, 0);
        }
        let residual = &block.residual[..area];
        let coeffs = &mut work[..area];
        let backend = syntax.samples.backend();
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let sparse = is_near_binary_or_sparse(backend, residual);

        let mut row_dims: InlineVec<InverseTransform2dDim, 4> =
            InlineVec::empty(InverseTransform2dDim::Identity);
        let mut col_dims: InlineVec<InverseTransform2dDim, 4> =
            InlineVec::empty(InverseTransform2dDim::Identity);
        let mut cand_dims = [(
            InverseTransform2dDim::Identity,
            InverseTransform2dDim::Identity,
        ); 16];
        for (i, &tx_type) in types.iter().enumerate() {
            let r = get_transform_1d_type(tx_type as usize, TransformPass::Row, w, use_ddt)
                .map_err(|_| TileWriterError::Unsupported("1d row transform"))?;
            let c = get_transform_1d_type(tx_type as usize, TransformPass::Col, h, use_ddt)
                .map_err(|_| TileWriterError::Unsupported("1d col transform"))?;
            cand_dims[i] = (r, c);
            if !row_dims.contains(&r) {
                let _ = row_dims.push(r);
            }
            if !col_dims.contains(&c) {
                let _ = col_dims.push(c);
            }
        }
        let mut row_scores = [0.0f32; 4];
        for (i, &r) in row_dims.iter().enumerate() {
            let fwd = ForwardTransform2d::new(
                log2_w,
                log2_h,
                r,
                InverseTransform2dDim::Identity,
                self.bit_depth,
            )
            .map_err(kernel)?;
            kernels()
                .forward_transform_2d(backend, &fwd, residual, coeffs)
                .map_err(kernel)?;
            row_scores[i] = coefficient_cost(backend, coeffs, self.lambda, (log2_w, log2_h))[0];
        }
        let mut col_scores = [0.0f32; 4];
        for (i, &c) in col_dims.iter().enumerate() {
            let fwd = ForwardTransform2d::new(
                log2_w,
                log2_h,
                InverseTransform2dDim::Identity,
                c,
                self.bit_depth,
            )
            .map_err(kernel)?;
            kernels()
                .forward_transform_2d(backend, &fwd, residual, coeffs)
                .map_err(kernel)?;
            col_scores[i] = coefficient_cost(backend, coeffs, self.lambda, (log2_w, log2_h))[0];
        }
        let mut row_order: InlineVec<(f32, InverseTransform2dDim), 4> =
            InlineVec::empty((0.0, InverseTransform2dDim::Identity));
        for (i, &r) in row_dims.iter().enumerate() {
            if r != InverseTransform2dDim::Identity {
                let _ = row_order.push((row_scores[i], r));
            }
        }
        crate::sort_small_by(&mut row_order, |a, b| a.0 < b.0);
        let mut col_order: InlineVec<(f32, InverseTransform2dDim), 4> =
            InlineVec::empty((0.0, InverseTransform2dDim::Identity));
        for (i, &c) in col_dims.iter().enumerate() {
            if c != InverseTransform2dDim::Identity {
                let _ = col_order.push((col_scores[i], c));
            }
        }
        crate::sort_small_by(&mut col_order, |a, b| a.0 < b.0);

        let row_limit = row_order.first().map_or(0.0, |&(s, _)| s * 1.35);
        let col_limit = col_order.first().map_or(0.0, |&(s, _)| s * 1.35);
        let mut id_1d: InlineVec<(f32, usize), 8> = InlineVec::empty((0.0, 0));
        let mut mask = 0u16;
        for (i, &tx_type) in types.iter().enumerate() {
            let (r, c) = cand_dims[i];
            let r_score = row_dims
                .iter()
                .position(|&x| x == r)
                .map_or(0.0, |p| row_scores[p]);
            let c_score = col_dims
                .iter()
                .position(|&x| x == c)
                .map_or(0.0, |p| col_scores[p]);
            let t_cost = type_costs.map_or(0.0, |tc| tc.base_cost(tx_type) as f32);
            let mut sep = r_score + c_score + t_cost;
            if tcq_frame && tx_class(tx_type as usize) == TransformClass::TwoD {
                sep *= 0.95;
            }
            let r_ok = row_order
                .iter()
                .enumerate()
                .any(|(k, &(s, tr))| tr == r && (k < 2 || s <= row_limit));
            let c_ok = col_order
                .iter()
                .enumerate()
                .any(|(k, &(s, tc))| tc == c && (k < 2 || s <= col_limit));
            let idtx_fsc =
                tx_type == TxType::Idtx && syntax.uses_fsc(&TransformBlock { tx_type, ..*tx });
            let protected = is_protected_tx(syntax, tx_type, eob_skip)
                || (tx_type == TxType::Idtx && (sparse || idtx_fsc))
                || (r != InverseTransform2dDim::Identity && r == c)
                || (r != InverseTransform2dDim::Identity
                    && c != InverseTransform2dDim::Identity
                    && r_ok
                    && c_ok)
                || (r != InverseTransform2dDim::Identity
                    && c != InverseTransform2dDim::Identity
                    && types
                        .iter()
                        .enumerate()
                        .all(|(j, _)| !(cand_dims[j].0 == c && cand_dims[j].1 == r)));
            if protected {
                mask |= 1 << i;
            } else if r == InverseTransform2dDim::Identity || c == InverseTransform2dDim::Identity {
                let _ = id_1d.push((sep, i));
            }
        }
        crate::sort_small_by(&mut id_1d, |a, b| a.0 < b.0);
        let id_limit = id_1d.first().map_or(0.0, |&(s, _)| s * 1.15);
        for (k, &(s, i)) in id_1d.iter().enumerate() {
            if k < 2 || s <= id_limit {
                mask |= 1 << i;
            }
        }
        Ok(mask)
    }

    /// Analytical Level-0 RD proxy in sample Q24 units for one transform of the started block.
    fn proxy_model_cost(
        &self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (block, [levels, dequant]): &mut (PrimaryBlock, [Vec<i32>; 2]),
        ctx: &ProxyContext<'_>,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let lambda_q8 = self.coeff_lambda_q8(tx)?;
        let dq = Quantizer::dq_denom_without_tcq(ctx.log2_w, ctx.log2_h);
        let dq_sq_4 = 4 * u128::from(dq) * u128::from(dq);
        if block.empty {
            if tx.tx_type != TxType::DctDct && !ctx.allow_all_zero {
                return Ok(None);
            }
            let rd = u128::from(lambda_q8) * u128::from(ctx.skip_zero_bits) * dq_sq_4;
            return Ok(Some(rd));
        }
        let (params, forward, coeffs) = self.primary(syntax, tx, block)?;
        let len = coeffs.len();
        let mut user_4x4 = [0u8; 16];
        let rdoq_block = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let tx_fsc = ctx.fsc_costs.is_some() && syntax.uses_fsc(tx);
        let tcq_2d =
            ctx.tcq_frame && !tx_fsc && tx_class(tx.tx_type as usize) == TransformClass::TwoD;
        let quantizer = rdoq_block.quantizer(DEADZONE_ROUNDING_Q8).map_err(kernel)?;
        levels.resize(len, 0);
        if dequant.len() < len {
            dequant.resize(len, 0);
        }
        let dequant_slice = &mut dequant[..len];
        let (nonzero, error) = kernels()
            .quantize_error(
                syntax.samples.backend(),
                &quantizer,
                coeffs,
                levels,
                dequant_slice,
            )
            .map_err(kernel)?;
        let (_, _, mean_gain) = kernel_gain_bounds(tx.tx_type, ctx.log2_w, ctx.log2_h, ctx.use_ddt);
        let gain_q16 = (mean_gain * 65536.0).round().max(1.0) as u128;
        let ac_nz_in = nonzero.saturating_sub(usize::from(levels[0] != 0));
        let parity = syntax
            .parity_hiding(tx)
            .filter(|_| ac_nz_in >= ParityHiding::MIN_AC as usize);
        let moved = hide::<CdfCoeffRates>(
            parity,
            (&rdoq_block, coeffs, lambda_q8),
            None,
            (levels, dequant_slice),
        )?;
        let moved_q16 = (moved * (gain_q16 as i128)) >> 16;
        if nonzero == 0 {
            if tx.tx_type != TxType::DctDct && !ctx.allow_all_zero {
                return Ok(None);
            }
            let scaled_err_q16 = (u128::from(error) * gain_q16).saturating_add_signed(moved_q16);
            let rd =
                (scaled_err_q16 + u128::from(lambda_q8) * u128::from(ctx.skip_zero_bits)) * dq_sq_4;
            return Ok(Some(rd));
        }
        let eob_nz = match nonzero {
            1 if levels[0] != 0 => 1,
            _ => eob(syntax.samples.backend(), tx, levels)?,
        };
        let mut type_cost_for =
            |cand_eob: usize| -> core::result::Result<Option<u32>, TileWriterError> {
                if cand_eob > 0
                    && syntax
                        .inferred_luma_tx_type(tx, cand_eob)?
                        .is_some_and(|t| t != tx.tx_type)
                {
                    return Ok(None);
                }
                if self.lossless || (tx_fsc && !syntax.leaf_is_inter()) {
                    return Ok(Some(0));
                }
                let Some(costs) = ctx.type_costs else {
                    return Ok(Some(0));
                };
                let cost = match costs {
                    TypeCostTable::Intra(c) => {
                        if cand_eob == 1 {
                            0
                        } else {
                            c[tx.tx_type as usize]
                        }
                    }
                    TypeCostTable::Inter(c) => {
                        if cand_eob == 1
                            && syntax.inferred_luma_tx_type(tx, 1)? == Some(TxType::DctDct)
                        {
                            return Ok((tx.tx_type == TxType::DctDct).then_some(0));
                        }
                        let (adj_w, adj_h) = (ctx.log2_w.min(5), ctx.log2_h.min(5));
                        let max_diag = (1usize << adj_w) + (1usize << adj_h) - 4;
                        let p = cand_eob - 1;
                        let eoby = p >> adj_w;
                        let diag = (p - (eoby << adj_w)) + eoby;
                        let diag_ctx = if diag < 2 {
                            1
                        } else if diag > max_diag {
                            2
                        } else {
                            0
                        };
                        c[diag_ctx][tx.tx_type as usize]
                    }
                };
                Ok((cost != u32::MAX).then_some(cost))
            };
        let scan = coefficient_scan(tx)?;
        let scaled_err_q16 = (u128::from(error) * gain_q16).saturating_add_signed(moved_q16);
        if tx_fsc && let Some(fsc_costs) = ctx.fsc_costs {
            let Some((coded_eob, fsc_bits)) =
                fsc_rate_q8(fsc_costs, scan, ctx.log2_w.min(5), levels)
            else {
                return Ok(None);
            };
            let Some(type_cost) = type_cost_for(coded_eob)? else {
                return Ok(None);
            };
            let rate_q8 = eob_rate_q8(ctx, coded_eob) + fsc_bits + u64::from(type_cost);
            let rd = (scaled_err_q16 + u128::from(lambda_q8) * u128::from(rate_q8)) * dq_sq_4;
            return Ok(Some(rd));
        }
        let Some(type_cost) = type_cost_for(eob_nz)? else {
            return Ok(None);
        };
        let adj_w = ctx.log2_w.min(5);
        let w_stride = 1usize << adj_w;
        let w_mask = w_stride - 1;
        let h_limit = levels.len() >> adj_w;
        let class = tx_class(tx.tx_type as usize);
        let tcq_shift = u32::from(syntax.uses_tcq(tx));
        let mut hr_level_avg = 0u32;
        let mut mag_bits = 0u64;
        let mut zero_bits = 0u64;
        let mut ac_nz = 0usize;
        let mut tiers = [0u8; 1024];
        let use_table = !(eob_nz <= 8 && levels.len() > 64);
        if use_table {
            proxy_tiers(
                syntax.samples.backend(),
                w_stride,
                h_limit,
                levels,
                &mut tiers,
            );
        }
        for (idx, &pos_u16) in scan[..eob_nz].iter().enumerate() {
            let pos = usize::from(pos_u16);
            let row = pos >> adj_w;
            let col = pos & w_mask;
            let tier = if use_table {
                usize::from(tiers[pos])
            } else {
                proxy_tier_at(levels, w_stride, h_limit, pos, row, col)
            };
            let is_lf = match class {
                TransformClass::TwoD => row + col < 4,
                TransformClass::Horizontal => col < 2,
                TransformClass::Vertical => row < 2,
            };
            let is_last = idx + 1 == eob_nz;
            let base = if is_last {
                &ctx.tables.eob[usize::from(!is_lf)]
            } else {
                let band = match (class == TransformClass::TwoD, is_lf) {
                    (true, true) => 0,
                    (true, false) => {
                        if row + col >= 8 {
                            2
                        } else {
                            1
                        }
                    }
                    (false, true) => 3,
                    (false, false) => 4,
                };
                &ctx.tables.base[band][tier]
            };
            let abs = levels[pos].unsigned_abs();
            if abs == 0 {
                zero_bits += u64::from(base[0]);
                continue;
            }
            if idx > 0 {
                ac_nz += 1;
            }
            let base_lim = if is_lf { 4u32 } else { 2u32 };
            let br_row = &ctx.tables.br[usize::from(!is_lf)][tier];
            if abs <= base_lim {
                mag_bits += u64::from(base[abs as usize]) + 256;
            } else {
                let th = base_lim + 1;
                let max_level = if is_lf { 18 } else { 16 } - tcq_shift;
                let mut cost = u64::from(base[th as usize]) + 256;
                if abs < max_level {
                    let mut rem = abs - th;
                    for _ in 0..4 {
                        if rem < 3 {
                            cost += u64::from(br_row[rem as usize]);
                            break;
                        }
                        cost += u64::from(br_row[3]);
                        rem -= 3;
                    }
                } else {
                    let rem_x = (abs - max_level) >> tcq_shift;
                    let rice_m = hr_level_avg.checked_ilog2().unwrap_or(0).clamp(1, 6);
                    let rice_k = rice_m + 1;
                    let c_max = (rice_m + 4).min(6);
                    let quot = rem_x >> rice_m;
                    let golomb_bits = if quot < c_max {
                        (quot + 1).min(c_max) + rice_m
                    } else {
                        let shifted = rem_x - (c_max << rice_m) + (1 << rice_k);
                        let length = shifted.ilog2();
                        c_max
                            + (length - rice_k + 1)
                                .min(crate::encoder_syntax::MAX_GOLOMB_PREFIX_BITS)
                            + length
                    };
                    hr_level_avg = (rem_x + hr_level_avg) >> 1;
                    cost += 4 * u64::from(br_row[3]) + (u64::from(golomb_bits) << 8);
                }
                mag_bits += cost;
            }
        }
        if parity.is_some() && ac_nz >= ParityHiding::MIN_AC as usize {
            mag_bits = mag_bits.saturating_sub(192);
        }
        let eob_bits = eob_rate_q8(ctx, eob_nz);
        let rate_q8 = eob_bits + mag_bits + zero_bits + u64::from(type_cost);
        let mut rd = (scaled_err_q16 + u128::from(lambda_q8) * u128::from(rate_q8)) * dq_sq_4;
        if tcq_2d {
            rd = rd * 95 / 100;
        }
        Ok(Some(rd))
    }

    /// Surviving IST candidates of the started block `tx`, gated by the outer-corner
    /// truncation bound and `G_IST + slack >= G_plain`, sorted descending by `G_IST`.
    pub(crate) fn ist_candidates(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (ist_probe, trials): (usize, usize),
        (block_energy, best_cost): (Option<u64>, u128),
    ) -> core::result::Result<IstCandidates, TileWriterError> {
        let mut ranked = InlineVec::empty((0, Ist::OFF));
        if trials == 0 {
            return Ok(ranked);
        }
        let mut buffers = self.block.take().unwrap_or_default();
        let res = self.ranked_ist(
            syntax,
            tx,
            (ist_probe, trials),
            (block_energy, best_cost),
            &mut buffers.0,
        );
        self.block = Some(buffers);
        ranked = res?;
        ranked.truncate(trials);
        Ok(ranked)
    }

    fn ranked_ist(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (ist_probe, trials): (usize, usize),
        (block_energy, best_cost): (Option<u64>, u128),
        block: &mut PrimaryBlock,
    ) -> core::result::Result<IstCandidates, TileWriterError> {
        let mut ranked = InlineVec::empty((0, Ist::OFF));
        let sets = if trials >= 12 {
            syntax.ist_sets(tx)?.min(4)
        } else {
            syntax.ist_sets(tx)?.min(RANKED_IST_SETS)
        };
        let first_ist = Ist {
            sec_tx_type: 1,
            set: 0,
        };
        let Some(first_params) = syntax.secondary_transform(&TransformBlock {
            ist: first_ist,
            ..*tx
        })?
        else {
            return Ok(ranked);
        };
        let first_layout = secondary_transform_layout(&first_params)?;
        let header = syntax.ist_header_costs(tx, ist_probe, &mut self.rates.0)?;
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let dq_no_tcq = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let backend = syntax.samples.backend();
        let (params, forward, coeffs) = self.primary(syntax, tx, block)?;
        let corner = Corner::new(backend, &first_layout, coeffs).map_err(kernel)?;
        if let Some(energy) = block_energy
            && best_cost < u128::MAX
            && ist_outer_corner_pruned(
                (energy, corner.corner_energy(), best_cost),
                (tx.tx_type, log2_w, log2_h, dq_no_tcq),
                (self.lambda, header.min_floor_bits),
            )
        {
            return Ok(ranked);
        }
        let is_inter = syntax.leaf_is_inter();
        let lambda_q8 = self.lambda.coefficient_q8(dq_no_tcq).max(1);
        let coeff_unit_q24 =
            u64::try_from((1u128 << 40) / u128::from(lambda_q8)).unwrap_or(u64::MAX);
        let tcq_on = !self.candidate && !self.trial && !self.scalar && syntax.tcq_enabled();
        let [base_sign_lf_q8, base_sign_hf_q8] =
            CdfCoeffRates::new(syntax, tx, &mut self.rates.0).ist_base_sign_q8();
        let score_params = IstScoreParams {
            coeff_unit_q24,
            dq_no_tcq,
            tcq_on,
            base_sign_lf_q8,
            base_sign_hf_q8,
        };
        let mut user_4x4 = [0u8; 16];
        let rdoq_block = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let scan = coefficient_scan(tx)?;
        let g_plain = ist::plain_rd_score(&rdoq_block, coeffs, scan, &score_params);
        let slack = tx_choice::ist_margins_q8(trials.min(usize::from(u8::MAX)) as u8, is_inter)
            .map(|(s, _)| s);
        for set in 0..sets {
            if !is_inter
                && set >= 4
                && header.mps[usize::from(set)] > header.mps[0].saturating_add(6 * 256)
            {
                continue;
            }
            for sec_tx_type in 1..=3 {
                let ist = Ist { sec_tx_type, set };
                let Some(sec_params) =
                    syntax.secondary_transform(&TransformBlock { ist, ..*tx })?
                else {
                    continue;
                };
                let layout = secondary_transform_layout(&sec_params)?;
                let score = ist::rd_score(backend, &layout, &corner, &rdoq_block, &score_params);
                let header_delta = i64::from(header.sec_delta[usize::from(sec_tx_type)])
                    + i64::from(header.mps[usize::from(set)]);
                let g_ist = score - header_delta;
                if slack.is_none_or(|slack| g_ist.saturating_add(slack) >= g_plain) {
                    ranked
                        .push((g_ist, ist))
                        .ok_or(TileWriterError::Unsupported(
                            "more IST kernels than IST_KERNELS",
                        ))?;
                }
            }
        }
        crate::sort_small_by_key(&mut ranked, |&(g_ist, _)| core::cmp::Reverse(g_ist));
        Ok(ranked)
    }

    /// `D + lambda * R` of luma block `tx` coded as `levels`, from its exact
    /// reconstruction and the frozen CDF rows; `None` when the decoder would
    /// infer another type for the levels, or when the cost is not below `limit`.
    /// The `energy` of a residual that is all visible gives the error of the
    /// levels before the inverse transform. Kernels in integers miss up to
    /// 1/128 of the energy, rounding to samples hides up to a quarter for each,
    /// and an eighth of the error covers most samples that clip.
    pub(crate) fn luma_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (levels, eob): (&[i32], Option<usize>),
        (limit, energy): (u128, Option<u64>),
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let eob = known_eob(syntax.samples.backend(), tx, levels, eob)?;
        if !tx_choice::codes_type(syntax, tx, eob)? {
            return Ok(None);
        }
        let lambda = self.lambda;
        let below = |distortion, rate| {
            Some(RdCost { distortion, rate }.cost(lambda)).filter(|&cost| cost < limit)
        };
        let known = match self.coded {
            Some((untyped, _)) => Some(typed_rate(syntax, tx, (levels, eob), untyped)?),
            None => None,
        };
        let least = known.unwrap_or(Bits(0));
        let bound = match (self.coded, energy) {
            (Some((_, error)), Some(energy)) => {
                let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
                let dq = i64::from(Quantizer::dq_denom_without_tcq(log2_w, log2_h));
                let (min_gain, max_gain, _) =
                    kernel_gain_bounds(tx.tx_type, log2_w, log2_h, syntax.uses_ddt());
                let ratio_q16 = ((min_gain / max_gain) * 65536.0).floor().max(0.0) as u64;
                let err_gain_q16 = if error <= 0 {
                    (min_gain * 65536.0).ceil()
                } else {
                    (min_gain * 65536.0).floor()
                }
                .max(0.0) as i64;
                let scaled_energy = (u128::from(energy) * u128::from(ratio_q16)) >> 16;
                let scaled_err = i128::from(error) * i128::from(dq * dq) * i128::from(err_gain_q16)
                    / (64 * 65536);
                let sse_est =
                    u64::try_from((scaled_energy as i128 + scaled_err).max(0)).unwrap_or(u64::MAX);
                let rounding = energy / 128 + (1 << (log2_w + log2_h)) / 4 + 8;
                (sse_est / 8 * 7).saturating_sub(rounding)
            }
            _ => 0,
        };
        if below(bound, least).is_none() {
            return Ok(None);
        }
        let distortion = self.coded_sse(syntax, tx, levels, eob)?;
        if below(distortion, least).is_none() {
            return Ok(None);
        }
        let mut sink = RateSink::frozen();
        let mut walked = || block_rate(syntax, &mut sink, tx, levels, false, Some(eob));
        let rate = match known {
            Some(rate) => {
                debug_assert_eq!(walked()?, rate);
                rate
            }
            None => walked()?,
        };
        Ok(below(distortion, rate))
    }

    /// The squared error of `tx` coded as `levels` with `eob`.
    pub(crate) fn coded_sse(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        levels: &[i32],
        eob: usize,
    ) -> core::result::Result<u64, TileWriterError> {
        if eob == 0 {
            return Ok(syntax.samples.block_sse(tx)?);
        }
        let quant = (self.qindex, self.bit_depth);
        let [residual, _, dequant] = &mut self.scratch;
        tx_choice::decode_residual(syntax, tx, (levels, Some(eob)), quant, [residual, dequant])?;
        Ok(syntax.samples.residual_sse(tx, residual)?)
    }
}

fn promote_adst_adst(
    ranked: &mut [(u128, usize)],
    types: &[TxType],
    keep: usize,
    syntax: &IntraTileSyntax,
    eob_skip: u8,
) {
    let Some(rest_offset) = ranked[keep..]
        .iter()
        .position(|&(_, index)| types[index] == TxType::AdstAdst)
    else {
        return;
    };
    let adst_pos = keep + rest_offset;
    let (adst_cost, cutoff_cost) = (ranked[adst_pos].0, ranked[keep - 1].0);
    if adst_cost < u128::MAX
        && cutoff_cost < u128::MAX
        && adst_cost.saturating_mul(100) <= cutoff_cost.saturating_mul(110)
        && let Some(slot) = (1..keep)
            .rev()
            .find(|&k| !is_protected_tx(syntax, types[ranked[k].1], eob_skip))
    {
        ranked.swap(slot, adst_pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::IntraModes;
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::intra_frame::IST_LATER_KERNELS;
    use crate::padded_source::Source;
    use crate::preset::PRESETS;
    use crate::rd::coeff_rate::RowCaches;
    use crate::test_support::refs_for;
    use crate::{Config, SourceFrame};
    use splot_core::headers::frame::TxMode;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    fn test_syntax(bit_depth: BitDepthIdc, intra_ist: bool) -> IntraTileSyntax {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                intra_ist,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let refs = refs_for(&seq);
        let frame = build_key_frame_header(
            &seq,
            120,
            0,
            &crate::headers::FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: TxMode::Select,
                reduced_tx_set: 0,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &frame, &refs, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        syntax
    }

    #[test]
    fn adst_adst_survives_keep_2_without_displacing_slot_0_or_protected_slots() {
        let mut syntax = test_syntax(BitDepthIdc::Eight, true);
        let root = syntax.superblock_root(0, 0);
        let mut node = root;
        for part in [
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
        ] {
            node = syntax.children(node, part).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let _ = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap();

        let types = [
            TxType::AdstDct,
            TxType::DctAdst,
            TxType::AdstAdst,
            TxType::Idtx,
        ];
        let mut ranked = [(100u128, 0), (105, 1), (115, 2), (200, 3)];
        promote_adst_adst(&mut ranked, &types, 2, &syntax, 0);
        assert_eq!(types[ranked[0].1], TxType::AdstDct);
        assert_eq!(types[ranked[1].1], TxType::AdstAdst);

        let mut protected = [(100u128, 0), (105, 3), (115, 2), (200, 1)];
        promote_adst_adst(&mut protected, &types, 2, &syntax, 3);
        assert_eq!(types[protected[0].1], TxType::AdstDct);
        assert_eq!(types[protected[1].1], TxType::Idtx);

        let mut far = [(100u128, 0), (105, 1), (116, 2), (200, 3)];
        promote_adst_adst(&mut far, &types, 2, &syntax, 0);
        assert_eq!(types[far[1].1], TxType::DctAdst);
    }

    #[test]
    fn outer_corner_truncation_never_prunes_winning_ist_and_later_kernels_handles_7_sets() {
        IST_LATER_KERNELS.set([0; 7]);
        let mut later = IST_LATER_KERNELS.get();
        later[6] += 1;
        IST_LATER_KERNELS.set(later);
        assert_eq!(IST_LATER_KERNELS.get()[6], 1);

        let mut syntax = test_syntax(BitDepthIdc::Eight, true);
        let mut cfg = Config::new(64, 64);
        cfg.bit_depth = BitDepth::Eight;
        let luma: Vec<u16> = (0..64 * 64)
            .map(|i| {
                let (x, y) = (i % 64, i / 64);
                let ramp = (x % 8) * 14 + (y % 8) * 11;
                (40 + ramp + ((x * 7 + y * 13) % 29)) as u16
            })
            .collect();
        let chroma = vec![128u16; 32 * 32];
        let frame_src = SourceFrame::new(&cfg, 0, [luma, chroma.clone(), chroma]).unwrap();
        let source = Source::new(&frame_src, cfg.chroma, 64, 64);
        syntax.samples.set_source(&source).unwrap();

        let root = syntax.superblock_root(0, 0);
        let mut node = root;
        for part in [
            Partition::Horz,
            Partition::Vert,
            Partition::Horz,
            Partition::Vert,
        ] {
            node = syntax.children(node, part).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let luma_tx = syntax.plan_leaf(&leaf, IntraModes::DC).unwrap()[0];
        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let mut coder = SourceResidualCoder::new((1, 1), 120, BitDepth::Eight, &PRESETS[0], lambda);
        coder.start_block(&mut syntax, &luma_tx).unwrap();
        let plain = coder.code_type(&mut syntax, &luma_tx).unwrap();
        let energy = syntax.samples.whole_sse(&luma_tx).unwrap().unwrap();
        let plain_cost = coder
            .luma_cost(
                &mut syntax,
                &luma_tx,
                (&plain.levels, None),
                (u128::MAX, Some(energy)),
            )
            .unwrap()
            .unwrap();

        let mut cache = RowCaches::default();
        let header = syntax.ist_header_costs(&luma_tx, 2, &mut cache).unwrap();
        let (log2_w, log2_h) = tx_log2(luma_tx.tx_size).unwrap();
        let dq = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let backend = syntax.samples.backend();
        for set in 0..syntax.ist_sets(&luma_tx).unwrap() {
            for sec_tx_type in 1..=3u8 {
                let ist = Ist { sec_tx_type, set };
                let tx = TransformBlock { ist, ..luma_tx };
                let sec_params = syntax.secondary_transform(&tx).unwrap().unwrap();
                let layout = secondary_transform_layout(&sec_params).unwrap();
                let mut buffers = coder.block.take().unwrap_or_default();
                let (_, _, coeffs) = coder.primary(&syntax, &luma_tx, &mut buffers.0).unwrap();
                let corner = Corner::new(backend, &layout, coeffs).unwrap();
                coder.block = Some(buffers);
                let pruned = ist_outer_corner_pruned(
                    (energy, corner.corner_energy(), plain_cost),
                    (luma_tx.tx_type, log2_w, log2_h, dq),
                    (lambda, header.min_floor_bits),
                );
                let d = coder.code_type(&mut syntax, &tx).unwrap();
                let cand_cost = coder
                    .luma_cost(
                        &mut syntax,
                        &tx,
                        (&d.levels, None),
                        (plain_cost, Some(energy)),
                    )
                    .unwrap();
                if cand_cost.is_some() {
                    assert!(!pruned, "winning IST {ist:?} was pruned");
                }
            }
        }
    }

    #[test]
    fn fsc_proxy_rate_matches_writer_for_intra_and_inter() {
        use crate::headers::{FrameFilterParams, InterFrameParams, build_inter_frame_header};
        use crate::rd::coeff_rate::{RateSink, block_rate};

        for bit_depth in [BitDepthIdc::Eight, BitDepthIdc::Ten] {
            let depth = if matches!(bit_depth, BitDepthIdc::Eight) {
                BitDepth::Eight
            } else {
                BitDepth::Ten
            };
            let seq = build_encoder_sequence_header(&EncoderStreamParams {
                width: 128,
                height: 128,
                bit_depth,
                chroma: ChromaFormatIdc::Yuv420,
                sb_size: SuperblockSize::Block64x64,
                tools: EncoderToolFlags {
                    fsc: true,
                    ..EncoderToolFlags::default()
                },
            })
            .unwrap();
            let mut refs = refs_for(&seq);
            let key_core = build_key_frame_header(
                &seq,
                96,
                0,
                &FrameFilterParams::default(),
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
            .unwrap();
            let key_start = refs.frame_start(&key_core).unwrap();
            let mut key_syn =
                IntraTileSyntax::with_start(&seq, &key_core, &refs, &key_start, 0).unwrap();
            let kroot = key_syn.superblock_root(0, 0);
            key_syn.begin_superblock(kroot);
            let mut knode = kroot;
            for part in [
                Partition::Horz,
                Partition::Vert,
                Partition::Horz,
                Partition::Vert,
            ] {
                knode = key_syn.children(knode, part).unwrap()[0];
            }
            let kleaf = key_syn.leaf(knode).unwrap();
            let ktx = key_syn
                .plan_leaf(
                    &kleaf,
                    IntraModes {
                        fsc: true,
                        ..IntraModes::DC
                    },
                )
                .unwrap()[0];
            let lambda = Lambda::from_qindex(96, depth).unwrap();
            let mut kcoder = SourceResidualCoder::new((1, 1), 96, depth, &PRESETS[6], lambda);
            let ksetup = kcoder.build_proxy_setup(&mut key_syn, &ktx, true).unwrap();
            let kctx = ksetup.context(false, false);
            let kscan = coefficient_scan(&ktx).unwrap();
            let mut klevels = vec![0i32; kscan.len()];
            for (bob, vals) in [
                (0usize, &[(0usize, 3i32), (1, -20), (3, 1)][..]),
                (kscan.len() / 2, &[(0, -2), (4, 18), (5, -1)][..]),
                (kscan.len() - 1, &[(0, 5)][..]),
            ] {
                klevels.fill(0);
                for &(off, v) in vals {
                    klevels[usize::from(kscan[bob + off])] = v;
                }
                let (coded_eob, fsc_bits) =
                    fsc_rate_q8(kctx.fsc_costs.unwrap(), kscan, kctx.log2_w.min(5), &klevels)
                        .unwrap();
                let proxy_bits = eob_rate_q8(&kctx, coded_eob) + fsc_bits;
                let mut sink = RateSink::frozen();
                let writer_bits = block_rate(
                    &mut key_syn,
                    &mut sink,
                    &ktx,
                    &klevels,
                    false,
                    Some(coded_eob),
                )
                .unwrap();
                assert_eq!(Bits(proxy_bits), writer_bits, "intra {depth:?} bob={bob}");
            }

            let (recon, tend) = key_syn.finish();
            let settled = refs
                .settled(
                    key_core,
                    crate::encoder_syntax::SharedRecon::new(recon.freeze()),
                    &key_start,
                    &[tend],
                    &[],
                )
                .unwrap();
            refs.store(settled, Default::default()).unwrap();
            let inter_core = build_inter_frame_header(
                &seq,
                refs.header_view(),
                &InterFrameParams {
                    base_q_idx: 96,
                    order_hint: 1,
                    refresh_frame_flags: 1 << 1,
                    show_frame: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut isyn = IntraTileSyntax::new(&seq, &inter_core.core, &refs, 0).unwrap();
            let iroot = isyn.superblock_root(0, 0);
            isyn.begin_superblock(iroot);
            let mut inode = iroot;
            for part in [
                Partition::Horz,
                Partition::Vert,
                Partition::Horz,
                Partition::Vert,
            ] {
                inode = isyn.children(inode, part).unwrap()[0];
            }
            let ileaf = isyn.leaf(inode).unwrap();
            let itx = TransformBlock {
                tx_type: TxType::Idtx,
                ..isyn
                    .plan_inter_leaf(
                        &ileaf,
                        crate::encoder_syntax::InterPrediction::Single(
                            crate::encoder_syntax::InterModes {
                                ref_frame: 0,
                                mode: crate::encoder_syntax::InterMode::Global,
                                drl: 0,
                                mv: crate::encoder_syntax::MotionVector::default(),
                                filter: splot_recon::InterpolationFilter::EightTap,
                                precision: None,
                                amvd: false,
                                interintra: None,
                                bawp: None,
                            },
                        ),
                    )
                    .unwrap()[0]
            };
            let mut icoder = SourceResidualCoder::new((1, 1), 96, depth, &PRESETS[6], lambda);
            let isetup = icoder.build_proxy_setup(&mut isyn, &itx, true).unwrap();
            let ictx = isetup.context(false, false);
            let iscan = coefficient_scan(&itx).unwrap();
            let mut ilevels = vec![0i32; iscan.len()];
            for bob in [0usize, 5, iscan.len() - 2] {
                ilevels.fill(0);
                ilevels[usize::from(iscan[bob])] = 4;
                ilevels[usize::from(iscan[bob + 1])] = -25;
                let (coded_eob, fsc_bits) =
                    fsc_rate_q8(ictx.fsc_costs.unwrap(), iscan, ictx.log2_w.min(5), &ilevels)
                        .unwrap();
                let TypeCostTable::Inter(c) = ictx.type_costs.unwrap() else {
                    panic!("expected inter type costs");
                };
                let (adj_w, adj_h) = (ictx.log2_w.min(5), ictx.log2_h.min(5));
                let max_diag = (1usize << adj_w) + (1usize << adj_h) - 4;
                let p = coded_eob - 1;
                let eoby = p >> adj_w;
                let diag = (p - (eoby << adj_w)) + eoby;
                let diag_ctx = if diag < 2 {
                    1
                } else if diag > max_diag {
                    2
                } else {
                    0
                };
                let type_cost = c[diag_ctx][itx.tx_type as usize];
                let proxy_bits = eob_rate_q8(&ictx, coded_eob) + fsc_bits + u64::from(type_cost);
                let mut sink = RateSink::frozen();
                let writer_bits =
                    block_rate(&mut isyn, &mut sink, &itx, &ilevels, false, Some(coded_eob))
                        .unwrap();
                assert_eq!(Bits(proxy_bits), writer_bits, "inter {depth:?} bob={bob}");
            }
        }
    }

    fn oracle_near_binary_or_sparse(residual: &[i32]) -> bool {
        let mut uniq = Vec::new();
        let mut nz = 0usize;
        for &v in residual {
            nz += usize::from(v != 0);
            if uniq.len() < 4 && !uniq.contains(&v) {
                uniq.push(v);
            }
        }
        uniq.len() <= 3 || nz * 8 <= residual.len()
    }

    fn oracle_proxy_tiers(w: usize, h: usize, levels: &[i32]) -> Vec<u8> {
        const OFFSETS: [(usize, usize); 5] = [(0, 1), (0, 2), (1, 0), (1, 1), (2, 0)];
        let mut out = vec![0u8; w * h];
        for r in 0..h {
            for c in 0..w {
                let sum: u32 = OFFSETS
                    .iter()
                    .map(|&(dr, dc)| {
                        if r + dr < h && c + dc < w {
                            levels[(r + dr) * w + (c + dc)].unsigned_abs().min(3)
                        } else {
                            0
                        }
                    })
                    .sum();
                out[r * w + c] = match sum {
                    0 => 0,
                    1..=6 => 1,
                    _ => 2,
                };
            }
        }
        out
    }

    #[test]
    fn is_near_binary_or_sparse_simd_matches_scalar_oracle() {
        let backend = crate::test_simd_backend();
        let check = |data: &[i32]| {
            assert_eq!(
                is_near_binary_or_sparse(backend, data),
                oracle_near_binary_or_sparse(data),
                "len={}",
                data.len()
            );
        };
        check(&[]);
        for len in 1..=15 {
            for k in 1..=5usize {
                let vals: Vec<i32> = (0..len).map(|i| (i % k) as i32).collect();
                check(&vals);
            }
        }
        let extremes = [i32::MIN, i32::MAX, 0, -1, 1];
        for k in 1..=5usize {
            let vals: Vec<i32> = (0..40).map(|i| extremes[i % k]).collect();
            check(&vals);
        }
        for len in [16usize, 32, 64, 256, 1024, 4096] {
            let exact = len / 8;
            for nz in [0, exact.saturating_sub(1), exact, exact + 1] {
                let mut vals = vec![0i32; len];
                for (i, slot) in vals.iter_mut().take(nz).enumerate() {
                    *slot = (i as i32) + 1;
                }
                check(&vals);
            }
            let three_vals: Vec<i32> = (0..len).map(|i| [i32::MIN, 0, i32::MAX][i % 3]).collect();
            check(&three_vals);
            let four_vals: Vec<i32> = (0..len)
                .map(|i| [i32::MIN, -7, 7, i32::MAX][i % 4])
                .collect();
            check(&four_vals);
        }
    }

    #[test]
    fn proxy_tiers_simd_matches_scalar_oracle() {
        let backend = crate::test_simd_backend();
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            seed
        };
        let edge_vals = [i32::MIN, i32::MAX, -4, -3, -2, -1, 0, 1, 2, 3, 4];
        for w in [4usize, 8, 16, 32] {
            for h in [4usize, 8, 16, 32] {
                let area = w * h;
                let mut cases = vec![
                    vec![0i32; area],
                    (0..area).map(|i| edge_vals[i % edge_vals.len()]).collect(),
                    (0..area)
                        .map(|_| {
                            if next().trailing_zeros() >= 3 {
                                edge_vals[(next() as usize) % edge_vals.len()]
                            } else {
                                0
                            }
                        })
                        .collect(),
                    (0..area)
                        .map(|_| ((next() >> 33) % 13) as i32 - 6)
                        .collect(),
                ];
                let mut spikes = vec![0i32; area];
                for r in h.saturating_sub(2)..h {
                    for c in w.saturating_sub(2)..w {
                        spikes[r * w + c] = if (r + c) & 1 == 0 { i32::MIN } else { i32::MAX };
                    }
                }
                cases.push(spikes);
                for levels in &cases {
                    let mut tiers = [0xFFu8; 1024];
                    proxy_tiers(backend, w, h, levels, &mut tiers);
                    let expected = oracle_proxy_tiers(w, h, levels);
                    assert_eq!(&tiers[..area], expected.as_slice(), "shape {w}x{h}");
                    for pos in 0..area {
                        assert_eq!(
                            proxy_tier_at(levels, w, h, pos, pos / w, pos % w),
                            usize::from(expected[pos]),
                            "direct lookup {w}x{h} pos={pos}"
                        );
                    }
                }
            }
        }
    }
}
