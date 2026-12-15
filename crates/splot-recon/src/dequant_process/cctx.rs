// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.14.6 get dequant process of a cross-chroma transform pair: the § 7.14.4 dequantization of the U and V blocks and their rotation, in one pass over the coefficients.

use fearless_simd::{Simd, SimdBase as _, i32x8};
use splot_core::simd::SimdBackend;

use super::{DequantBlockParams, dequant_block_prefix, dequant_lanes, group_quantizers};
use crate::sample_range::zero_padded_group;
use crate::{ReconError, Result};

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
    [u_out, v_out]: [&mut [i32]; 2],
) -> Result<usize> {
    let [u, v] = params;
    if (v.tx_width, v.tx_height) != (u.tx_width, u.tx_height) {
        return Err(ReconError::InvalidParameter {
            context: "InvalidDequantBlockShape",
        });
    }
    let u_coded = dequant_block_prefix(u, quant[0].len(), u_out.len())?;
    let v_coded = dequant_block_prefix(v, quant[1].len(), v_out.len())?;
    let coded = u_coded.max(v_coded);
    let out = [&mut u_out[..coded], &mut v_out[..coded]];
    splot_core::with_simd!(backend, simd => pair_groups(simd, params, quant, rotation, out))?;
    Ok(coded)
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
    use crate::BitDepth;
    use crate::math::round2_signed_i32;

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
                        assert_eq!((written, uo, vo), (coded, wu, wv));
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
