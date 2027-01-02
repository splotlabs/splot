// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.4 dequantization process.

use std::sync::{Arc, OnceLock};

use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase as _, SimdInt as _, i32x8, u8x16, u32x4, u32x8, u64x2,
};
use splot_core::simd::SimdBackend;

use splot_tables::tables::quantizer::QUANTIZER_MATRIX;

use crate::error::{len_err, param_err};
use crate::intra_dc_math::round2_u32;
use crate::sample_range::zero_padded_group;
use crate::{BitDepth, Result};

pub(crate) mod cctx;

pub use cctx::{CCTX_MTX, dequantize_cctx_pair_with};

const MAX_DEQUANT_DIM: usize = 32;
const QUANT_TABLE_BITS: u32 = 3;
const QM_WEIGHT_SHIFT: u32 = 5;

/// AV2 § 7.14.4 per-coefficient dequantization (steps 3-8).
#[must_use]
pub fn dequant_coefficient(quant_coeff: i32, q2: u32, dq_denom: u32, bit_depth: BitDepth) -> i32 {
    let sign = if quant_coeff < 0 { -1 } else { 1 };
    let dq = round2_u32(
        quant_coeff.unsigned_abs().wrapping_mul(q2) & 0xFF_FFFF,
        QUANT_TABLE_BITS as u8,
    );
    let bound = 1i32 << (7 + u32::from(bit_depth.bits()));
    (sign * (dq / dq_denom.max(1)) as i32).clamp(-bound, bound - 1)
}

/// Caller-resolved parameters for the AV2 § 7.14.4 transform-block dequantization (the non-quantization-matrix path).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DequantBlockParams {
    /// DC quantizer for the `(0, 0)` coefficient (`get_dc_quant`).
    pub dc_quant: u32,
    /// AC quantizer for every non-DC coefficient (`get_ac_quant`).
    pub ac_quant: u32,
    /// Dequantized block width `Min(32, Tx_Width`txSz`)` (4, 8, 16, or 32).
    pub tx_width: usize,
    /// Dequantized block height `Min(32, Tx_Height`txSz`)` (4, 8, 16, or 32).
    pub tx_height: usize,
    /// Dequant denominator `1 << shift`.
    pub dq_denom: u32,
    /// Active decoded bit depth.
    pub bit_depth: BitDepth,
    /// § 7.14.4 built-in quantization-matrix weighting (`useQm`).
    pub qm: Option<QmDequant>,
}

/// Frame-level § 7.14.4 built-in quantization-matrix levels, carried on the decode workspace when `using_qmatrix == 1`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QmFrameLevels {
    /// `qm_y`0`, `qm_u`0`, `qm_v`0` (Y/U/V), used when `tw > 8 || th > 8`.
    pub levels_gt8: [u8; 3],
    /// `SegQMLevelY/U/V`, indexed as `segment_id`.
    pub levels_le8: [[u8; 3]; 16],
}

/// § 7.14.4 built-in quantization-matrix selection for a transform block, resolved by the caller from `segLvl`, `plane`, and `txSz`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QmDequant {
    /// `segLvl` quantization-matrix level (`< NUM_CUSTOM_QMS`).
    pub seg_level: usize,
    /// `plane > 0` (chroma selects the second `Quantizer_Matrix` plane row).
    pub plane_is_chroma: bool,
    /// Caller-resolved `Qm_Offset`txSz` (from `splot_tables` `QM_OFFSET`).
    pub qm_offset: usize,
    /// § 7.14.4 `UserQmsegLvl`plane`, selected by the caller for transform shape `t`.
    pub user: Option<QmUserPlane>,
}

const QM_SQ: [(usize, usize); 3] = [(4, 0), (8, 16), (32, 336)];
const QM_RECT: [(usize, usize, usize, usize); 3] = [
    (4, 8, 1360, 1392),
    (16, 32, 1680, 2192),
    (4, 32, 3344, 3472),
];

const fn pack_qm(nibs: &mut [u8], esc: &mut [u8], offs: &mut [u16; 30]) -> usize {
    let (mut ni, mut ei, mut lp) = (0usize, 0usize, 0);
    while lp < 30 {
        offs[lp] = ei as u16;
        let (src, mut prev, mut sz) = (&QUANTIZER_MATRIX[lp / 2][lp % 2], 0i32, 0);
        while sz < 3 {
            let ((side, off), (rw, rh, roff, _)) = (QM_SQ[sz], QM_RECT[sz]);
            let mut idx = 0;
            while idx < side * side + rw * rh {
                let val = if idx < side * side {
                    if idx % side < idx / side {
                        idx += 1;
                        continue;
                    }
                    src[off + idx]
                } else {
                    src[roff + idx - side * side]
                };
                let d = val as i32 - prev;
                let nib = if matches!(d, -7..=7) {
                    (d + 7) as u8
                } else {
                    if !esc.is_empty() {
                        esc[ei] = val;
                    }
                    ei += 1;
                    15
                };
                if !nibs.is_empty() {
                    nibs[ni >> 1] |= nib << ((ni & 1) << 2);
                }
                (prev, idx, ni) = (val as i32, idx + 1, ni + 1);
            }
            sz += 1;
        }
        lp += 1;
    }
    ei
}

const QM_ESC_LEN: usize = pack_qm(&mut [], &mut [], &mut [0; 30]);
static QM_PACKED: ([u8; 30 * 1246 / 2], [u8; QM_ESC_LEN], [u16; 30]) = {
    let (mut nibs, mut esc, mut offs) = ([0; 30 * 1246 / 2], [0; QM_ESC_LEN], [0; 30]);
    pack_qm(&mut nibs, &mut esc, &mut offs);
    (nibs, esc, offs)
};

static EXPANDED_QM: [OnceLock<Box<[u8; 3600]>>; 30] = [const { OnceLock::new() }; 30];

#[inline(never)]
fn expand_qm_plane(lp: usize) -> Box<[u8; 3600]> {
    let mut dst = Box::new([0u8; 3600]);
    let (mut ni, mut ei, mut prev) = (lp * 1246, usize::from(QM_PACKED.2[lp]), 0i32);
    let mut next_val = || {
        let nib = (QM_PACKED.0[ni >> 1] >> ((ni & 1) << 2)) & 0xF;
        let val = if nib < 15 {
            prev += i32::from(nib) - 7;
            prev as u8
        } else {
            let raw = QM_PACKED.1[ei];
            (ei, prev) = (ei + 1, i32::from(raw));
            raw
        };
        ni += 1;
        val
    };
    for ((n, off), (w, h, o1, o2)) in QM_SQ.into_iter().zip(QM_RECT) {
        for y in 0..n {
            for x in y..n {
                let v = next_val();
                (dst[off + y * n + x], dst[off + x * n + y]) = (v, v);
            }
        }
        for i in 0..w * h {
            let v = next_val();
            (dst[o1 + i], dst[o2 + (i % w) * h + i / w]) = (v, v);
        }
    }
    for (w, h, sw, sx, sy, so, o1, o2) in [
        (16, 16, 32, 2, 2, 336, 80, 80),
        (8, 16, 16, 2, 2, 1680, 1424, 1552),
        (4, 16, 4, 1, 2, 3344, 2704, 2768),
        (8, 32, 16, 2, 1, 1680, 2832, 3088),
    ] {
        for i in 0..w * h {
            let v = dst[so + (i / w) * sy * sw + (i % w) * sx];
            (dst[o1 + i], dst[o2 + (i % w) * h + i / w]) = (v, v);
        }
    }
    dst
}

fn expanded_qm_plane(seg_level: usize, plane_is_chroma: bool) -> Option<&'static [u8; 3600]> {
    let lp = seg_level.checked_mul(2)? + usize::from(plane_is_chroma);
    Some(EXPANDED_QM.get(lp)?.get_or_init(|| expand_qm_plane(lp)))
}

impl QmDequant {
    /// The built-in `Quantizer_Matrix` weights of the first `len` raster coefficients of the block, `None` for a user matrix or a region the table does not cover.
    #[must_use]
    pub fn built_in_weights(&self, len: usize) -> Option<&'static [u8]> {
        if self.user.is_some() {
            return None;
        }
        expanded_qm_plane(self.seg_level, self.plane_is_chroma)?
            .get(self.qm_offset..self.qm_offset.checked_add(len)?)
    }
}

/// One immutable user-defined quantizer-matrix plane used by § 7.14.4.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QmUserPlane {
    /// Fundamental matrix width (8 for every AV2 fundamental QM transform).
    pub width: usize,
    /// Fundamental matrix height (8 for square, 4 for wide, 8 for tall).
    pub height: usize,
    /// Row-major non-zero weights.
    pub values: Arc<[u8]>,
}

#[cfg(test)]
pub(crate) fn dequantize_block(
    params: &DequantBlockParams,
    quant: &[i32],
    out: &mut [i32],
) -> Result<usize> {
    dequantize_block_with(crate::test_backend(), params, quant, out)
}

/// AV2 § 7.14.4 dequantization over a `tx_width * tx_height` row-major transform block using caller-selected `backend`.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn dequantize_block_with(
    backend: SimdBackend,
    params: &DequantBlockParams,
    quant: &[i32],
    out: &mut [i32],
) -> Result<usize> {
    let written = dequant_block_prefix(params, quant.len(), out.len())?;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = backend.avx512_v4()
        && quant.len() >= 32
        && let Some(qm) = &params.qm
        && let Some(weights) = qm.built_in_weights(quant.len())
    {
        crate::avx512_v4::dequant_block(v4, params, weights, quant, &mut out[..written]);
        return Ok(written);
    }
    splot_core::with_simd!(backend, simd => dequantize_groups(simd, params, quant, &mut out[..written]))?;
    Ok(written)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn qm_weighted_lanes_v4(
    q: core::arch::x86_64::__m512i,
    m: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let high = _mm512_mullo_epi32(_mm512_srli_epi32::<16>(q), m);
    let low_base = _mm512_mullo_epi32(_mm512_and_si512(q, _mm512_set1_epi32(0xFFFF)), m);
    let low = _mm512_srli_epi32::<{ QM_WEIGHT_SHIFT }>(_mm512_add_epi32(
        low_base,
        _mm512_set1_epi32(1 << (QM_WEIGHT_SHIFT - 1)),
    ));
    let wide = _mm512_slli_epi32::<{ 16 - QM_WEIGHT_SHIFT }>(high);
    let sum = _mm512_add_epi32(wide, low);
    let over = _mm512_cmpneq_epu32_mask(
        _mm512_srli_epi32::<{ 16 + QM_WEIGHT_SHIFT }>(high),
        _mm512_setzero_si512(),
    ) | _mm512_cmplt_epu32_mask(sum, wide);
    _mm512_mask_blend_epi32(over, sum, _mm512_set1_epi32(-1))
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn dequant_lanes_v4(
    coeff: core::arch::x86_64::__m512i,
    q2: core::arch::x86_64::__m512i,
    total_shift: core::arch::x86_64::__m128i,
    bound: i32,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let zero = _mm512_setzero_si512();
    let mag = _mm512_abs_epi32(coeff);
    let prod = _mm512_and_si512(_mm512_mullo_epi32(mag, q2), _mm512_set1_epi32(0x00FF_FFFF));
    let scaled = _mm512_srl_epi32(
        _mm512_add_epi32(prod, _mm512_set1_epi32(1 << (QUANT_TABLE_BITS - 1))),
        total_shift,
    );
    let neg = _mm512_cmplt_epi32_mask(coeff, zero);
    let signed = _mm512_mask_sub_epi32(scaled, neg, zero, scaled);
    _mm512_min_epi32(
        _mm512_max_epi32(signed, _mm512_set1_epi32(-bound)),
        _mm512_set1_epi32(bound - 1),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn dequant_block_v4(
    params: &DequantBlockParams,
    qm_weights: &[u8],
    quant: &[i32],
    out: &mut [i32],
) {
    use crate::avx512_v4::{load_i32x16, load_u8x16, store_i32x16};
    use core::arch::x86_64::*;
    let denom_shift = params.dq_denom.max(1).trailing_zeros();
    let total_shift = _mm_cvtsi32_si128((QUANT_TABLE_BITS + denom_shift) as i32);
    let bound = 1i32 << (7 + u32::from(params.bit_depth.bits()));
    let ac = params.ac_quant as i32;
    let mut first_arr = [ac; 16];
    first_arr[0] = params.dc_quant as i32;
    let (first_base, ac_base) = (load_i32x16(&first_arr), _mm512_set1_epi32(ac));
    let qlen = quant.len().min(out.len()).min(qm_weights.len());
    let (Some(q_in), Some(w_in), Some(o_in)) = (
        quant.get(..qlen),
        qm_weights.get(..qlen),
        out.get_mut(..qlen),
    ) else {
        return;
    };
    let step = |base, q: &[i32; 16], w: &[u8; 16], dst: &mut [i32; 16]| {
        let q2 = qm_weighted_lanes_v4(base, _mm512_cvtepu8_epi32(load_u8x16(w)));
        store_i32x16(
            dst,
            dequant_lanes_v4(load_i32x16(q), q2, total_shift, bound),
        );
    };
    let (qchunks, qtail) = q_in.as_chunks::<16>();
    for (g, ((q, w), dst)) in qchunks
        .iter()
        .zip(w_in.as_chunks().0)
        .zip(o_in.as_chunks_mut().0)
        .enumerate()
    {
        step(if g == 0 { first_base } else { ac_base }, q, w, dst);
    }
    if !qtail.is_empty()
        && let (Some(q), Some(w), Some(d)) =
            (q_in.last_chunk(), w_in.last_chunk(), o_in.last_chunk_mut())
    {
        step(ac_base, q, w, d);
    }
    let rem_zero = out.len().saturating_sub(qlen);
    if rem_zero > 0 {
        debug_assert!(rem_zero < MAX_DEQUANT_DIM);
        let zero = _mm512_setzero_si512();
        if let Some(first) = out.get_mut(qlen..).and_then(<[i32]>::first_chunk_mut::<16>) {
            store_i32x16(first, zero);
        }
        let ztail = rem_zero & 15;
        if ztail > 0
            && let Some(last) = out.last_chunk_mut::<16>()
        {
            let keep = u16::MAX << (16 - ztail);
            store_i32x16(last, _mm512_mask_mov_epi32(load_i32x16(last), keep, zero));
        }
    }
}

fn dequant_block_prefix(
    params: &DequantBlockParams,
    quant_len: usize,
    out_len: usize,
) -> Result<usize> {
    let (tx_width, tx_height) = (params.tx_width, params.tx_height);
    if !matches!(tx_width, 4 | 8 | 16 | 32) || !matches!(tx_height, 4 | 8 | 16 | 32) {
        return Err(param_err("InvalidDequantBlockShape"));
    }
    if quant_len > tx_width * tx_height || out_len != tx_width * tx_height {
        return Err(len_err(0, 0));
    }
    if !params.dq_denom.max(1).is_power_of_two() {
        return Err(param_err("InvalidDequantDenominator"));
    }
    Ok(quant_len.next_multiple_of(tx_width))
}

#[inline(always)]
fn dequantize_groups<S: Simd>(
    simd: S,
    params: &DequantBlockParams,
    quant: &[i32],
    out: &mut [i32],
) -> Result<()> {
    let denom_shift = params.dq_denom.max(1).trailing_zeros();
    let bound = 1i32 << (7 + u32::from(params.bit_depth.bits()));
    let (groups, tail) = quant.as_chunks::<8>();
    let (out_groups, out_half) = out.as_chunks_mut::<8>();
    let (coded, rest) = out_groups.split_at_mut(groups.len());
    let dq = |q, q2| dequant_lanes(simd, i32x8::load_array(simd, q), q2, denom_shift, bound).into();
    if params.qm.is_none() {
        if let (Some((out0, out_rest)), Some((q0, q_rest))) =
            (coded.split_first_mut(), groups.split_first())
        {
            let ac = params.ac_quant;
            *out0 = dq(
                *q0,
                u32x8::load_array(simd, [params.dc_quant, ac, ac, ac, ac, ac, ac, ac]),
            );
            if !out_rest.is_empty() {
                let ac_q = u32x8::splat(simd, ac);
                for (out, &quant) in out_rest.iter_mut().zip(q_rest) {
                    *out = dq(quant, ac_q);
                }
            }
        }
    } else {
        for (group, (out, &quant)) in coded.iter_mut().zip(groups).enumerate() {
            *out = dq(quant, group_quantizers(simd, params, group, 8)?);
        }
    }
    let last = if tail.is_empty() {
        i32x8::splat(simd, 0)
    } else {
        let v = i32x8::load_array(simd, zero_padded_group(tail));
        let q2 = group_quantizers(simd, params, groups.len(), tail.len())?;
        dequant_lanes(simd, v, q2, denom_shift, bound)
    };
    if let Some((first, zeros)) = rest.split_first_mut() {
        *first = last.into();
        for z in zeros.iter_mut().take(MAX_DEQUANT_DIM / 8 - 1) {
            *z = [0; 8];
        }
        debug_assert!(out_half.is_empty());
    } else if let Ok(half) = <&mut [i32; 4]>::try_from(out_half) {
        *half = simd.split_i32x8(last).0.into();
    }
    Ok(())
}

#[inline(always)]
fn group_quantizers<S: Simd>(
    simd: S,
    params: &DequantBlockParams,
    group: usize,
    len: usize,
) -> Result<u32x8<S>> {
    let ac = params.ac_quant;
    let base = if group == 0 {
        u32x8::load_array(simd, [params.dc_quant, ac, ac, ac, ac, ac, ac, ac])
    } else {
        u32x8::splat(simd, ac)
    };
    let Some(qm) = params.qm.as_ref() else {
        return Ok(base);
    };
    let weights = qm_weights(simd, params, qm, 8 * group, len)?;
    Ok(qm_weighted_lanes(simd, base, weights))
}

#[inline]
fn load_bytes<const N: usize>(slice: &[u8]) -> [u8; N] {
    slice
        .first_chunk::<N>()
        .copied()
        .unwrap_or_else(|| zero_padded_group(slice))
}

#[inline]
fn qm_weights<S: Simd>(
    simd: S,
    params: &DequantBlockParams,
    qm: &QmDequant,
    start: usize,
    len: usize,
) -> Result<i32x8<S>> {
    if len == 0 {
        return Ok(i32x8::splat(simd, 0));
    }
    splot_core::in_scope!(simd, {
        let err = || param_err("InvalidQuantizerMatrixIndex");
        let bytes: u8x16<S> = if let Some(user) = &qm.user {
            let (tw, th, uw, uh, vals) = (
                params.tx_width,
                params.tx_height,
                user.width,
                user.height,
                &*user.values,
            );
            let at = |r: usize, c0: usize, c1: usize| -> Result<&[u8]> {
                let end = (r < uh && c1 < uw)
                    .then(|| r.checked_mul(uw)?.checked_add(c1))
                    .flatten()
                    .filter(|&p| p < vals.len())
                    .ok_or_else(err)?;
                Ok(&vals[end - (c1 - c0)..])
            };
            let from_u64 = |a, b| u64x2::load_array(simd, [a, b]).bitcast::<u8x16<S>>();
            let from_u32 = |a, b| u32x4::load_array(simd, [a, b, 0, 0]).bitcast::<u8x16<S>>();
            let row_u64 = |r, c0, c1| Ok(u64::from_le_bytes(load_bytes::<8>(at(r, c0, c1)?)));
            let row_u32 = |r, c0, c1| Ok(u32::from_le_bytes(load_bytes::<4>(at(r, c0, c1)?)));
            match (tw == th, tw) {
                (true, 4) => {
                    let r0 = (start >> 2) * 2;
                    let a = row_u64(r0, 0, (len.min(4) - 1) * 2)?;
                    let b = if len > 4 {
                        row_u64(r0 + 2, 0, (len - 5) * 2)?
                    } else {
                        0
                    };
                    let v = from_u64(a, b);
                    simd.unzip_low_u8x16(v, v)
                }
                (true, 16 | 32) => {
                    let sh = tw.trailing_zeros() - 3;
                    let (r, c0) = (
                        start >> (tw.trailing_zeros() + sh),
                        (start & (tw - 1)) >> sh,
                    );
                    let v = from_u32(row_u32(r, c0, c0 + ((len - 1) >> sh))?, 0);
                    let v = simd.zip_low_u8x16(v, v);
                    if tw == 32 {
                        simd.zip_low_u8x16(v, v)
                    } else {
                        v
                    }
                }
                (false, 4) => {
                    let r0 = start >> 2;
                    let a = row_u32(r0, 0, len.min(4) - 1)?;
                    let b = if len > 4 {
                        row_u32(r0 + 1, 0, len - 5)?
                    } else {
                        0
                    };
                    from_u32(a, b)
                }
                (true, 8) | (false, 8 | 16 | 32) => {
                    let (r, c0) = (start >> tw.trailing_zeros(), start & (tw - 1));
                    from_u64(row_u64(r, c0, c0 + len - 1)?, 0)
                }
                _ => return Err(err()),
            }
        } else {
            let row = qm
                .built_in_weights(start + len)
                .and_then(|row| row.get(start..))
                .ok_or_else(err)?;
            u64x2::load_array(simd, [u64::from_le_bytes(load_bytes::<8>(row)), 0]).bitcast()
        };
        let (low, high) = simd.widen_u16x8(simd.widen_u8x16(bytes).0);
        Ok(simd.combine_u32x4(low, high).bitcast())
    })
}

#[inline]
fn qm_weighted_lanes<S: Simd>(simd: S, q: u32x8<S>, m: i32x8<S>) -> u32x8<S> {
    splot_core::in_scope!(simd, {
        let m: u32x8<S> = m.max(i32x8::splat(simd, 0)).bitcast();
        let high = (q >> 16) * m;
        let low = ((q & 0xFFFF) * m + (1 << (QM_WEIGHT_SHIFT - 1))) >> QM_WEIGHT_SHIFT;
        let wide = high << (16 - QM_WEIGHT_SHIFT);
        let sum = wide + low;
        let over =
            (high >> (16 + QM_WEIGHT_SHIFT)).simd_ne(u32x8::splat(simd, 0)) | sum.simd_lt(wide);
        over.select(u32x8::splat(simd, u32::MAX), sum)
    })
}

#[inline(always)]
pub(crate) fn dequant_lanes<S: Simd>(
    simd: S,
    coeff: i32x8<S>,
    q2: u32x8<S>,
    denom_shift: u32,
    bound: i32,
) -> i32x8<S> {
    let sign = coeff >> (i32::BITS - 1);
    let magnitude = coeff.unsigned_abs();
    let product = (magnitude * q2) & 0x00FF_FFFF;
    let scaled: i32x8<S> =
        ((product + (1 << (QUANT_TABLE_BITS - 1))) >> (QUANT_TABLE_BITS + denom_shift)).bitcast();
    let signed = (scaled ^ sign) - sign;
    signed
        .max(i32x8::splat(simd, -bound))
        .min(i32x8::splat(simd, bound - 1))
}

#[cfg(test)]
fn quantization_matrix_weight(
    qm: &QmDequant,
    row: usize,
    col: usize,
    tx_width: usize,
    tx_height: usize,
) -> Result<i32> {
    let val = if let Some(user) = &qm.user {
        let (r, c) = if tx_width == tx_height {
            (
                row.saturating_mul(8) / tx_height,
                col.saturating_mul(8) / tx_width,
            )
        } else {
            (row, col)
        };
        (r < user.height && c < user.width)
            .then(|| r.checked_mul(user.width)?.checked_add(c))
            .flatten()
            .and_then(|pos| user.values.get(pos).copied())
    } else {
        let pos = qm
            .qm_offset
            .saturating_add(row.saturating_mul(tx_width))
            .saturating_add(col);
        (row < tx_height && col < tx_width)
            .then(|| {
                expanded_qm_plane(qm.seg_level, qm.plane_is_chroma)?
                    .get(pos)
                    .copied()
            })
            .flatten()
    };
    val.map(i32::from)
        .ok_or(param_err("InvalidQuantizerMatrixIndex"))
}

/// AV2 § 7.14.4 step 2 quantization-matrix-weighted quantizer `q2 = Round2(q * m, 5)`, computed in `i64` and clamped into `u32` so it is total (the built-in `Quantizer_Matrix` weights are non-negative).
#[must_use]
pub fn qm_weighted_quantizer(q: u32, m: i32) -> u32 {
    let product = i64::from(q) * i64::from(m);
    let rounded = (product + (1 << (QM_WEIGHT_SHIFT - 1))) >> QM_WEIGHT_SHIFT;
    rounded.clamp(0, i64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use splot_tables::tables::quantizer::QM_OFFSET;

    use super::*;
    use crate::ReconError;

    fn mk_params(tx_width: usize, tx_height: usize) -> DequantBlockParams {
        DequantBlockParams {
            dc_quant: 1,
            ac_quant: 1,
            tx_width,
            tx_height,
            dq_denom: 1,
            bit_depth: BitDepth::Eight,
            qm: None,
        }
    }

    pub(super) fn reference_dequantize(p: &DequantBlockParams, quant: &[i32]) -> Result<Vec<i32>> {
        let (tw, th) = (p.tx_width, p.tx_height);
        quant
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let q = if i == 0 { p.dc_quant } else { p.ac_quant };
                let q2 = match &p.qm {
                    Some(qm) => qm_weighted_quantizer(
                        q,
                        quantization_matrix_weight(qm, i / tw, i % tw, tw, th)?,
                    ),
                    None => q,
                };
                Ok(dequant_coefficient(c, q2, p.dq_denom, p.bit_depth))
            })
            .collect()
    }

    #[test]
    fn scalar_dequant_qm_and_validation_invariants() {
        use BitDepth::{Eight as B8, Ten as B10};
        for (coeff, q2, denom, bd, want) in [
            (4, 16, 1, B8, 8),
            (-4, 16, 1, B8, -8),
            (0, 16, 1, B8, 0),
            (8, 16, 4, B8, 4),
            (4096, 4096, 1, B8, 0),
            (0x100_0008, 1, 1, B8, 1),
            (0xFF_FFFF, 1, 1, B8, 32767),
            (-0xFF_FFFF, 1, 1, B8, -32768),
            (0xFF_FFFF, 1, 1, B10, 131_071),
        ] {
            assert_eq!(dequant_coefficient(coeff, q2, denom, bd), want);
        }
        assert_eq!(
            [
                qm_weighted_quantizer(8, 64),
                qm_weighted_quantizer(40, 32),
                qm_weighted_quantizer(100, 0)
            ],
            [16, 40, 0]
        );
        let _ = (
            dequant_coefficient(i32::MIN, u32::MAX, 0, B8),
            qm_weighted_quantizer(u32::MAX, i32::MAX),
        );
        let mut out = [0i32; 16];
        let prm = DequantBlockParams {
            dc_quant: 16,
            ac_quant: 32,
            ..mk_params(4, 4)
        };
        dequantize_block(&prm, &[1; 16], &mut out).unwrap();
        assert_eq!((out[0], &out[1..]), (2, &[4; 15][..]));
        let qm = QmDequant {
            seg_level: 0,
            plane_is_chroma: false,
            qm_offset: QM_OFFSET[0] as usize,
            user: None,
        };
        let qp = DequantBlockParams {
            dc_quant: 40,
            ac_quant: 40,
            qm: Some(qm.clone()),
            ..mk_params(4, 4)
        };
        dequantize_block(&qp, &[1; 16], &mut out).unwrap();
        assert_eq!(
            out.as_slice(),
            reference_dequantize(&qp, &[1; 16]).unwrap().as_slice()
        );
        assert!(QUANTIZER_MATRIX.iter().enumerate().all(|(l, p)| {
            expanded_qm_plane(l, false) == Some(&p[0]) && expanded_qm_plane(l, true) == Some(&p[1])
        }));
        let qm_c = QmDequant {
            plane_is_chroma: true,
            ..qm.clone()
        };
        assert_eq!(
            (
                quantization_matrix_weight(&qm, 0, 0, 4, 4).unwrap(),
                quantization_matrix_weight(&qm_c, 0, 0, 4, 4).unwrap(),
            ),
            (
                i32::from(QUANTIZER_MATRIX[0][0][0]),
                i32::from(QUANTIZER_MATRIX[0][1][0]),
            )
        );
        let bad_qm = QmDequant {
            seg_level: 99,
            ..qm.clone()
        };
        let bad_d = DequantBlockParams {
            dq_denom: 3,
            ..mk_params(4, 4)
        };
        assert!(matches!(
            [
                quantization_matrix_weight(&bad_qm, 0, 0, 4, 4).unwrap_err(),
                quantization_matrix_weight(&qm, 4, 0, 4, 4).unwrap_err(),
                quantization_matrix_weight(&qm, 0, 4, 4, 4).unwrap_err(),
                dequantize_block(&bad_d, &[7; 16], &mut out).unwrap_err(),
                dequantize_block(&mk_params(5, 4), &[0; 20], &mut [0; 20]).unwrap_err(),
                dequantize_block(&mk_params(4, 4), &[0; 17], &mut out).unwrap_err(),
            ],
            [
                ReconError::InvalidParameter { .. },
                ReconError::InvalidParameter { .. },
                ReconError::InvalidParameter { .. },
                ReconError::InvalidParameter { .. },
                ReconError::InvalidParameter { .. },
                ReconError::BufferLengthMismatch { .. },
            ]
        ));
    }

    #[test]
    fn lane_groups_match_the_per_coefficient_reference() {
        let selected = crate::kernel_backend::policy_and_backend()
            .1
            .without_avx512();
        let mut backends = vec![selected];
        if let Ok(sse2) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Sse2)
            && sse2 != selected
        {
            backends.push(sse2);
        }
        for backend in backends {
            let mut st = 0x2545_f491_4f6c_dd1du64;
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                for (tw, th) in [
                    (4, 4),
                    (4, 8),
                    (8, 4),
                    (8, 8),
                    (4, 16),
                    (16, 4),
                    (16, 8),
                    (8, 16),
                    (16, 16),
                    (32, 16),
                    (16, 32),
                    (32, 32),
                ] {
                    for (dq_shift, matrix) in [
                        (0u32, 0),
                        (1, 1),
                        (2, 2),
                        (3, 3),
                        (0, 4),
                        (0, 5),
                        (0, 6),
                        (0, 7),
                    ] {
                        let user = match matrix {
                            4 => QmUserPlane {
                                width: 8,
                                height: if tw > th { 4 } else { 8 },
                                values: (0..17).map(|v| (v * 7 % 255 + 1) as u8).collect(),
                            },
                            5 => QmUserPlane {
                                width: if tw == th { 10 } else { tw },
                                height: if tw == th { 10 } else { th },
                                values: (0..if tw == th { 100 } else { tw * th })
                                    .map(|v| match v % 3 {
                                        0 => 0,
                                        1 => 255,
                                        _ => ((v * 13) & 255) as u8,
                                    })
                                    .collect(),
                            },
                            6 => QmUserPlane {
                                width: usize::MAX,
                                height: 8,
                                values: vec![255; 16].into(),
                            },
                            7 => QmUserPlane {
                                width: 6,
                                height: 6,
                                values: (0..36).map(|v| if v & 1 == 0 { 0 } else { 255 }).collect(),
                            },
                            _ => QmUserPlane {
                                width: 8,
                                height: if tw > th { 4 } else { 8 },
                                values: (0..64).map(|v| (v * 7 % 255 + 1) as u8).collect(),
                            },
                        };
                        let qf = |n: u64| {
                            if matrix == 2 {
                                u32::MAX - (n % 9) as u32
                            } else {
                                (n % 8192) as u32 + 1
                            }
                        };
                        let qm = |st: &mut u64, qm_offset, user| {
                            Some(QmDequant {
                                seg_level: (crate::lcg_next(st) % 15) as usize,
                                plane_is_chroma: crate::lcg_next(st) % 2 == 1,
                                qm_offset,
                                user,
                            })
                        };
                        let prm = DequantBlockParams {
                            dc_quant: qf(crate::lcg_next(&mut st)),
                            ac_quant: qf(crate::lcg_next(&mut st)),
                            tx_width: tw,
                            tx_height: th,
                            dq_denom: 1 << dq_shift,
                            bit_depth: bd,
                            qm: match matrix {
                                0 => None,
                                1 => {
                                    let off = (crate::lcg_next(&mut st) % 2000) as usize;
                                    qm(&mut st, off, None)
                                }
                                2 => qm(&mut st, 3600 - 13, None),
                                _ => qm(&mut st, 0, Some(user)),
                            },
                        };
                        let samples = tw * th;
                        for pat in 0..4u8 {
                            let quant: Vec<i32> = (0..samples)
                                .map(|idx| match pat {
                                    0 => 0,
                                    1 => i32::MAX,
                                    2 => {
                                        if idx & 1 == 0 {
                                            i32::MIN
                                        } else {
                                            i32::MAX
                                        }
                                    }
                                    _ => (crate::lcg_next(&mut st) as i32) - (1 << 20),
                                })
                                .collect();
                            for len in [1, 4, 7, 8, 9, 32, 33, 47, 48, 49, samples - 5, samples] {
                                if len > samples {
                                    continue;
                                }
                                let rows = len.next_multiple_of(tw);
                                let exp = reference_dequantize(&prm, &quant[..len]).map(|mut v| {
                                    v.resize(rows, 0);
                                    v
                                });
                                let mut act = vec![i32::MIN; samples];
                                let got =
                                    dequantize_block_with(backend, &prm, &quant[..len], &mut act);
                                match exp {
                                    Ok(ref ev) => {
                                        assert_eq!(got.unwrap(), rows);
                                        assert_eq!(&act[..rows], &ev[..]);
                                        assert!(act[rows..].iter().all(|&v| v == i32::MIN));
                                        #[cfg(target_arch = "x86_64")]
                                        if let Some(wide) =
                                            crate::wide_kernels::test_support::avx512_backend()
                                        {
                                            let mut act512 = vec![i32::MIN; samples];
                                            let w512 = dequantize_block_with(
                                                wide,
                                                &prm,
                                                &quant[..len],
                                                &mut act512,
                                            )
                                            .unwrap();
                                            assert_eq!(w512, rows);
                                            assert_eq!(&act512[..rows], &ev[..]);
                                            assert!(act512[rows..].iter().all(|&v| v == i32::MIN));
                                        }
                                    }
                                    Err(err) => {
                                        assert_eq!(got.unwrap_err().to_string(), err.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
