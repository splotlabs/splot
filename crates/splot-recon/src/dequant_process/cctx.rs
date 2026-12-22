// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.6 get dequant process of a cross-chroma transform pair: the § 7.14.4 dequantization of the U and V blocks and their rotation, in one pass over the coefficients.

use fearless_simd::{Simd, SimdBase as _, i32x8};
use splot_core::simd::SimdBackend;

use super::{DequantBlockParams, dequant_block_prefix, dequant_lanes, group_quantizers};
use crate::Result;
use crate::sample_range::zero_padded_group;
use crate::wide_kernels::KernelSelection;

const CCTX_PREC_BITS: u32 = 8;

/// AV2 § 7.14.6 `Cctx_Mtx`: `cos, sin` << CCTX_PREC_BITS` of the rotation that `cctxType - 1` selects.
pub const CCTX_MTX: [[i32; 2]; 6] = [
    [181, 181],
    [222, 128],
    [128, 222],
    [181, -181],
    [222, -128],
    [128, -222],
];

/// AV2 § 7.14.6 dequantized coefficients of a cross-chroma pair: the § 7.14.4 `Dequant` blocks of U and V (`params`, `quant` and `out` in that order), rotated by `rotation`, the pair's `CCTX_MTX` row.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn dequantize_cctx_pair_with(
    backend: SimdBackend,
    params: [&DequantBlockParams; 2],
    quant: [&[i32]; 2],
    rotation: [i32; 2],
    out: [&mut [i32]; 2],
) -> Result<usize> {
    dequantize_cctx_pair_with_kernels(
        backend,
        KernelSelection::default(),
        params,
        quant,
        rotation,
        out,
    )
}

/// AV2 § 7.14.6 CCTX pair dequantization using `backend` and `kernels`.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn dequantize_cctx_pair_with_kernels(
    backend: SimdBackend,
    kernels: KernelSelection,
    params: [&DequantBlockParams; 2],
    quant: [&[i32]; 2],
    rotation: [i32; 2],
    [u_out, v_out]: [&mut [i32]; 2],
) -> Result<usize> {
    let [u, v] = params;
    if (v.tx_width, v.tx_height) != (u.tx_width, u.tx_height) {
        return Err(crate::error::param_err("InvalidDequantBlockShape"));
    }
    let u_coded = dequant_block_prefix(u, quant[0].len(), u_out.len())?;
    let v_coded = dequant_block_prefix(v, quant[1].len(), v_out.len())?;
    let coded = u_coded.max(v_coded);
    let out = [&mut u_out[..coded], &mut v_out[..coded]];
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && coded >= 32
        && (u.qm.is_some() || v.qm.is_some())
        && (quant[0].is_empty() || quant[0].len() >= 16)
        && (quant[1].is_empty() || quant[1].len() >= 16)
    {
        let u_qm = match &u.qm {
            None => Some(None),
            Some(qm) => qm.built_in_weights(quant[0].len()).map(Some),
        };
        let v_qm = match &v.qm {
            None => Some(None),
            Some(qm) => qm.built_in_weights(quant[1].len()).map(Some),
        };
        if let (Some(u_w), Some(v_w)) = (u_qm, v_qm) {
            let [u_slice, v_slice] = out;
            crate::avx512_v4::dequant_cctx_pair(
                v4,
                params,
                [u_w, v_w],
                quant,
                rotation,
                u_slice,
                v_slice,
            );
            return Ok(coded);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    splot_core::with_simd!(backend, simd => pair_groups(simd, params, quant, rotation, out))?;
    Ok(coded)
}

#[cfg(target_arch = "x86_64")]
const IOTA_16: [i32; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cctx_dequant16_v4(
    params: &DequantBlockParams,
    qm_weights: Option<&[u8]>,
    quant: &[i32],
    start: usize,
    total_shift: core::arch::x86_64::__m128i,
    bound: i32,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::{
        _mm512_add_epi32, _mm512_cvtepu8_epi32, _mm512_maskz_permutexvar_epi32, _mm512_set1_epi32,
        _mm512_setzero_si512,
    };
    if start >= quant.len() {
        return _mm512_setzero_si512();
    }
    let rem = quant.len() - start;
    let (coeff, tail_perm) = if rem >= 16 {
        let chunk = quant[start..].first_chunk::<16>().unwrap_or(&[0; 16]);
        (crate::avx512_v4::load_i32x16(chunk), None)
    } else if let Some(last) = quant.last_chunk::<16>() {
        let shift = (16 - rem) as i32;
        let idx = _mm512_add_epi32(
            crate::avx512_v4::load_i32x16(&IOTA_16),
            _mm512_set1_epi32(shift),
        );
        let mask = (1u16 << rem) - 1;
        let raw = crate::avx512_v4::load_i32x16(last);
        (
            _mm512_maskz_permutexvar_epi32(mask, idx, raw),
            Some((mask, idx)),
        )
    } else {
        return _mm512_setzero_si512();
    };
    let ac = params.ac_quant as i32;
    let base = if start == 0 {
        let first_arr = [
            params.dc_quant as i32,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
            ac,
        ];
        crate::avx512_v4::load_i32x16(&first_arr)
    } else {
        _mm512_set1_epi32(ac)
    };
    let q2 = if let Some(w) = qm_weights {
        let wv = if let Some((mask, idx)) = tail_perm {
            if let Some(last) = w.get(..quant.len()).and_then(<[u8]>::last_chunk::<16>) {
                let raw = _mm512_cvtepu8_epi32(crate::avx512_v4::load_u8x16(last));
                _mm512_maskz_permutexvar_epi32(mask, idx, raw)
            } else {
                _mm512_setzero_si512()
            }
        } else {
            let wc = w
                .get(start..)
                .and_then(<[u8]>::first_chunk::<16>)
                .unwrap_or(&[0; 16]);
            _mm512_cvtepu8_epi32(crate::avx512_v4::load_u8x16(wc))
        };
        super::qm_weighted_lanes_v4(base, wv)
    } else {
        base
    };
    super::dequant_lanes_v4(coeff, q2, total_shift, bound)
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn dequant_cctx_pair_v4(
    [u_params, v_params]: [&DequantBlockParams; 2],
    [u_qm, v_qm]: [Option<&[u8]>; 2],
    [u_quant, v_quant]: [&[i32]; 2],
    [cos, sin]: [i32; 2],
    u_out: &mut [i32],
    v_out: &mut [i32],
) {
    use core::arch::x86_64::{
        _mm_cvtsi32_si128, _mm512_add_epi32, _mm512_max_epi32, _mm512_min_epi32,
        _mm512_mullo_epi32, _mm512_set1_epi32, _mm512_srai_epi32, _mm512_sub_epi32,
    };
    let u_bound = clamp_bound(u_params);
    let v_bound = clamp_bound(v_params);
    let u_shift = _mm_cvtsi32_si128(
        (super::QUANT_TABLE_BITS + u_params.dq_denom.max(1).trailing_zeros()) as i32,
    );
    let v_shift = _mm_cvtsi32_si128(
        (super::QUANT_TABLE_BITS + v_params.dq_denom.max(1).trailing_zeros()) as i32,
    );
    let cos_v = _mm512_set1_epi32(cos);
    let sin_v = _mm512_set1_epi32(sin);
    let half = _mm512_set1_epi32(1 << (CCTX_PREC_BITS - 1));
    let u_lo = _mm512_set1_epi32(-u_bound);
    let u_hi = _mm512_set1_epi32(u_bound - 1);
    let v_lo = _mm512_set1_epi32(-v_bound);
    let v_hi = _mm512_set1_epi32(v_bound - 1);
    let coded = u_out.len().min(v_out.len());
    let (u_chunks, u_rem) = u_out[..coded].as_chunks_mut::<16>();
    let (v_chunks, _) = v_out[..coded].as_chunks_mut::<16>();
    let n = u_chunks.len().min(v_chunks.len());
    for g in 0..n {
        let u = cctx_dequant16_v4(u_params, u_qm, u_quant, 16 * g, u_shift, u_bound);
        let v = cctx_dequant16_v4(v_params, v_qm, v_quant, 16 * g, v_shift, v_bound);
        let ru_sum = _mm512_sub_epi32(_mm512_mullo_epi32(u, cos_v), _mm512_mullo_epi32(v, sin_v));
        let rv_sum = _mm512_add_epi32(_mm512_mullo_epi32(u, sin_v), _mm512_mullo_epi32(v, cos_v));
        let ru = _mm512_srai_epi32::<{ CCTX_PREC_BITS }>(_mm512_add_epi32(
            _mm512_add_epi32(ru_sum, _mm512_srai_epi32::<31>(ru_sum)),
            half,
        ));
        let rv = _mm512_srai_epi32::<{ CCTX_PREC_BITS }>(_mm512_add_epi32(
            _mm512_add_epi32(rv_sum, _mm512_srai_epi32::<31>(rv_sum)),
            half,
        ));
        crate::avx512_v4::store_i32x16(
            &mut u_chunks[g],
            _mm512_min_epi32(_mm512_max_epi32(ru, u_lo), u_hi),
        );
        crate::avx512_v4::store_i32x16(
            &mut v_chunks[g],
            _mm512_min_epi32(_mm512_max_epi32(rv, v_lo), v_hi),
        );
    }
    if !u_rem.is_empty()
        && let (Some(u_last), Some(v_last)) = (
            u_out[..coded].last_chunk_mut::<16>(),
            v_out[..coded].last_chunk_mut::<16>(),
        )
    {
        let tail_start = coded - 16;
        let u = cctx_dequant16_v4(u_params, u_qm, u_quant, tail_start, u_shift, u_bound);
        let v = cctx_dequant16_v4(v_params, v_qm, v_quant, tail_start, v_shift, v_bound);
        let ru_sum = _mm512_sub_epi32(_mm512_mullo_epi32(u, cos_v), _mm512_mullo_epi32(v, sin_v));
        let rv_sum = _mm512_add_epi32(_mm512_mullo_epi32(u, sin_v), _mm512_mullo_epi32(v, cos_v));
        let ru = _mm512_srai_epi32::<{ CCTX_PREC_BITS }>(_mm512_add_epi32(
            _mm512_add_epi32(ru_sum, _mm512_srai_epi32::<31>(ru_sum)),
            half,
        ));
        let rv = _mm512_srai_epi32::<{ CCTX_PREC_BITS }>(_mm512_add_epi32(
            _mm512_add_epi32(rv_sum, _mm512_srai_epi32::<31>(rv_sum)),
            half,
        ));
        crate::avx512_v4::store_i32x16(u_last, _mm512_min_epi32(_mm512_max_epi32(ru, u_lo), u_hi));
        crate::avx512_v4::store_i32x16(v_last, _mm512_min_epi32(_mm512_max_epi32(rv, v_lo), v_hi));
    }
}

#[inline]
fn pair_groups<S: Simd>(
    simd: S,
    [u_params, v_params]: [&DequantBlockParams; 2],
    [u_quant, v_quant]: [&[i32]; 2],
    [cos, sin]: [i32; 2],
    [u_out, v_out]: [&mut [i32]; 2],
) -> Result<()> {
    splot_core::in_scope!(simd, {
        let u_bound = clamp_bound(u_params);
        let v_bound = clamp_bound(v_params);
        let u_shift = u_params.dq_denom.max(1).trailing_zeros();
        let v_shift = v_params.dq_denom.max(1).trailing_zeros();
        let dequant = {
            #[inline(always)]
            |params: &DequantBlockParams,
             quant: &[i32],
             group: usize,
             denom_shift: u32,
             bound: i32| {
                let coded = &quant[quant.len().min(8 * group)..];
                let (lanes, len) = match coded.first_chunk() {
                    Some(lanes) => (*lanes, 8),
                    None if coded.is_empty() => return Ok(i32x8::splat(simd, 0)),
                    None => (zero_padded_group(coded), coded.len()),
                };
                let q2 = group_quantizers(simd, params, group, len)?;
                let lanes = i32x8::load_array(simd, lanes);
                Ok(dequant_lanes(simd, lanes, q2, denom_shift, bound))
            }
        };
        let round = {
            #[inline(always)]
            |sum: i32x8<S>| {
                (sum + (sum >> (i32::BITS - 1)) + (1 << (CCTX_PREC_BITS - 1))) >> CCTX_PREC_BITS
            }
        };
        let rotated = {
            #[inline(always)]
            |group: usize| -> Result<[i32x8<S>; 2]> {
                let u = dequant(u_params, u_quant, group, u_shift, u_bound)?;
                let v = dequant(v_params, v_quant, group, v_shift, v_bound)?;
                Ok([
                    round(u * cos - v * sin).clamp(-u_bound, u_bound - 1),
                    round(u * sin + v * cos).clamp(-v_bound, v_bound - 1),
                ])
            }
        };
        let (u_groups, u_half) = u_out.as_chunks_mut::<8>();
        let (v_groups, v_half) = v_out.as_chunks_mut::<8>();
        for (group, (u, v)) in u_groups.iter_mut().zip(v_groups.iter_mut()).enumerate() {
            let [next_u, next_v] = rotated(group)?;
            *u = next_u.into();
            *v = next_v.into();
        }
        if let (Ok(u), Ok(v)) = (
            <&mut [i32; 4]>::try_from(u_half),
            <&mut [i32; 4]>::try_from(v_half),
        ) {
            let [next_u, next_v] = rotated(u_groups.len())?;
            *u = simd.split_i32x8(next_u).0.into();
            *v = simd.split_i32x8(next_v).0.into();
        }
        Ok(())
    })
}

fn clamp_bound(params: &DequantBlockParams) -> i32 {
    1 << (7 + u32::from(params.bit_depth.bits()))
}

#[cfg(test)]
mod tests {
    use super::super::tests::reference_dequantize;
    use super::super::{QmDequant, QmUserPlane};
    use super::*;
    use crate::math::round2_signed_i32;
    use crate::{BitDepth, ReconError};

    fn rotate_pair(u: i32, v: i32, [cos, sin]: [i32; 2], bd: BitDepth) -> [i32; 2] {
        let bound = 1i32 << (u32::from(bd.bits()) + 7);
        [u * cos - v * sin, u * sin + v * cos]
            .map(|sum| round2_signed_i32(sum, CCTX_PREC_BITS).clamp(-bound, bound - 1))
    }

    fn pair(
        params: [&DequantBlockParams; 2],
        quant: [&[i32]; 2],
        rot: [i32; 2],
        out: [&mut [i32]; 2],
    ) -> Result<usize> {
        dequantize_cctx_pair_with(crate::test_backend(), params, quant, rot, out)
    }

    fn identity_params() -> DequantBlockParams {
        DequantBlockParams {
            dc_quant: 8,
            ac_quant: 8,
            tx_width: 4,
            tx_height: 4,
            dq_denom: 1,
            bit_depth: BitDepth::Eight,
            qm: None,
        }
    }

    #[test]
    fn cctx_pair_matches_oracle_clipping_rotation_and_validation() {
        let mut st = 0x9e37_79b9_7f4a_7c15u64;
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            for (tw, th) in [(4, 4), (4, 16), (8, 4), (8, 8), (16, 8), (32, 32)] {
                let samples = tw * th;
                for (case, &rot) in CCTX_MTX.iter().cycle().take(24).enumerate() {
                    let mut plane = |is_ch: bool| {
                        let mut qf = || {
                            let val = crate::lcg_next(&mut st);
                            if case % 4 == 3 {
                                u32::MAX - (val % 9) as u32
                            } else {
                                (val % 8192) as u32 + 1
                            }
                        };
                        let prm = DequantBlockParams {
                            dc_quant: qf(),
                            ac_quant: qf(),
                            tx_width: tw,
                            tx_height: th,
                            dq_denom: 1 << (case % 3),
                            bit_depth: bd,
                            qm: (case % 2 == 1).then_some(QmDequant {
                                seg_level: case % 15,
                                plane_is_chroma: is_ch,
                                qm_offset: 0,
                                user: (tw == th && case % 4 == 3).then(|| QmUserPlane {
                                    width: 8,
                                    height: 8,
                                    values: (1..=64).collect(),
                                }),
                            }),
                        };
                        let quant: Vec<i32> = (0..samples)
                            .map(|idx| match idx % 16 {
                                0 => i32::MIN,
                                1 => i32::MAX,
                                2 => 0,
                                _ => {
                                    (crate::lcg_next(&mut st) as i32)
                                        >> (crate::lcg_next(&mut st) % 24)
                                }
                            })
                            .collect();
                        (prm, quant)
                    };
                    let ((up, uq), (vp, vq)) = (plane(false), plane(true));
                    let lens = [0, 1, 3, 4, 7, 9, samples - 5, samples];
                    for (ul, vl) in lens.iter().flat_map(|&u| lens.map(|v| (u, v))) {
                        let coded = ul.max(vl).next_multiple_of(tw);
                        let dq = |prm, q: &[i32]| {
                            let mut out = reference_dequantize(prm, q).unwrap();
                            out.resize(coded, 0);
                            out
                        };
                        let (mut wu, mut wv) = (vec![i32::MAX; samples], vec![i32::MIN; samples]);
                        for (idx, (&u, &v)) in dq(&up, &uq[..ul])
                            .iter()
                            .zip(&dq(&vp, &vq[..vl]))
                            .enumerate()
                        {
                            [wu[idx], wv[idx]] = rotate_pair(u, v, rot, bd);
                        }
                        let (mut uo, mut vo) = (vec![i32::MAX; samples], vec![i32::MIN; samples]);
                        let written =
                            pair([&up, &vp], [&uq[..ul], &vq[..vl]], rot, [&mut uo, &mut vo])
                                .unwrap();
                        assert_eq!((written, &uo, &vo), (coded, &wu, &wv));
                        #[cfg(target_arch = "x86_64")]
                        if crate::wide_kernels::test_support::native_avx512().is_some() {
                            let resolved = splot_core::simd::resolve_backend(
                                splot_core::simd::SimdPolicy::Avx512,
                            )
                            .expect("avx512 host");
                            let (mut uo5, mut vo5) =
                                (vec![i32::MAX; samples], vec![i32::MIN; samples]);
                            let w5 = dequantize_cctx_pair_with_kernels(
                                crate::test_backend(),
                                KernelSelection::of(resolved),
                                [&up, &vp],
                                [&uq[..ul], &vq[..vl]],
                                rot,
                                [&mut uo5, &mut vo5],
                            )
                            .unwrap();
                            assert_eq!((w5, uo5, vo5), (coded, wu, wv));
                        }
                    }
                }
            }
            let bnd = 1i32 << (u32::from(bd.bits()) + 7);
            let prm = DequantBlockParams {
                bit_depth: bd,
                ..identity_params()
            };
            let (lo, hi) = ([-bnd - 5; 16], [bnd + 5; 16]);
            for &rot in &CCTX_MTX {
                for (uq, vq) in [(lo, lo), (lo, hi), (hi, lo), (hi, hi)] {
                    let [uc, vc] = [uq[0], vq[0]].map(|v| v.clamp(-bnd, bnd - 1));
                    let (mut uo, mut vo) = ([0; 16], [0; 16]);
                    pair([&prm, &prm], [&uq, &vq], rot, [&mut uo, &mut vo]).unwrap();
                    let [wu, wv] = rotate_pair(uc, vc, rot, bd);
                    assert_eq!((uo, vo), ([wu; 16], [wv; 16]));
                    assert!([wu, wv].iter().any(|&c| c == -bnd || c == bnd - 1));
                }
            }
        }
        let uq = [-108, -54, 0, 0, 0, 0, 0, 0, 54, 0, 0, 0, 54];
        let (mut uo, mut vo, id) = ([7; 16], [7; 16], identity_params());
        assert_eq!(
            pair([&id, &id], [&uq, &[]], CCTX_MTX[4], [&mut uo, &mut vo]).unwrap(),
            16
        );
        assert_eq!(uo, [-94, -47, 0, 0, 0, 0, 0, 0, 47, 0, 0, 0, 47, 0, 0, 0]);
        assert_eq!(vo, [54, 27, 0, 0, 0, 0, 0, 0, -27, 0, 0, 0, -27, 0, 0, 0]);
        let (mut u0, mut v0) = ([0; 16], [0; 32]);
        let tall = DequantBlockParams {
            tx_height: 8,
            ..id.clone()
        };
        assert!(matches!(
            pair([&id, &tall], [&[1], &[1]], CCTX_MTX[0], [&mut u0, &mut v0]),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            pair(
                [&id, &id],
                [&[1], &[1; 17]],
                CCTX_MTX[0],
                [&mut u0, &mut v0[..16]]
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert_eq!((u0, v0), ([0; 16], [0; 32]));
    }
}
