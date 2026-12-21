// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 transform-block reconstruction: the residual chain composition.
#![expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use splot_core::simd::SimdBackend;

use crate::dequant_process::{DequantBlockParams, dequantize_block_with_kernels};
use crate::inverse_transform_2d_outer::{InverseTransform2dOuter, inverse_transform_2d_outer_with};
use crate::reconstruct::reconstruct_add_residual_with;
use crate::secondary_transform::{
    SecondaryInverseTransform, SecondaryOutput, SecondaryQuant,
    secondary_inverse_transform_prefix_with, secondary_inverse_transform_quant_with,
};
use crate::{ReconSample, Result};

/// Reconstructs one transform block from its decoded quantized coefficients using `backend`.
#[expect(clippy::too_many_arguments)]
pub fn reconstruct_transform_block_residual_with<T: ReconSample>(
    backend: SimdBackend,
    prediction: &[T],
    quant: &[i32],
    dequant_params: &DequantBlockParams,
    transform: &InverseTransform2dOuter,
    dequant_scratch: &mut [i32],
    residual_scratch: &mut [i32],
    out: &mut [T],
) -> Result<()> {
    reconstruct_transform_block_residual_with_secondary_and_backend(
        backend,
        crate::KernelSelection::default(),
        prediction,
        quant,
        dequant_params,
        transform,
        None,
        dequant_scratch,
        residual_scratch,
        out,
    )
}

/// Reconstructs one transform block with an optional AV2 § 7.15.3 secondary inverse transform using `backend` and the wider kernels of `kernels`.
#[expect(clippy::too_many_arguments)]
pub fn reconstruct_transform_block_residual_with_secondary_and_backend<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    prediction: &[T],
    quant: &[i32],
    dequant_params: &DequantBlockParams,
    transform: &InverseTransform2dOuter,
    secondary: Option<&SecondaryInverseTransform>,
    dequant_scratch: &mut [i32],
    residual_scratch: &mut [i32],
    out: &mut [T],
) -> Result<()> {
    let coded = dequantize_with_secondary_and_backend(
        backend,
        kernels,
        dequant_params,
        quant,
        secondary,
        dequant_scratch,
    )?;
    inverse_transform_2d_outer_with(
        backend,
        transform,
        &dequant_scratch[..coded],
        residual_scratch,
    )?;
    reconstruct_add_residual_with(
        backend,
        prediction,
        residual_scratch,
        transform.bit_depth,
        out,
    )
}

/// Runs AV2 § 7.14.4 dequantization of `quant` into `dequant`, then the optional § 7.15.3 secondary inverse transform, using `backend` and `kernels`.
#[inline]
pub fn dequantize_with_secondary_and_backend(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    params: &DequantBlockParams,
    quant: &[i32],
    secondary: Option<&SecondaryInverseTransform>,
    dequant: &mut [i32],
) -> Result<usize> {
    let Some(secondary) = secondary else {
        return dequantize_block_with_kernels(backend, kernels, params, quant, dequant);
    };
    if params.qm.is_none()
        && (params.tx_width, params.tx_height) == (secondary.w, secondary.h)
        && quant.len() <= dequant.len()
    {
        let quantizers = (params.dc_quant, params.ac_quant, params.dq_denom);
        return secondary_inverse_transform_quant_with(
            backend,
            kernels,
            SecondaryQuant::Raster(quant),
            quantizers,
            secondary,
            SecondaryOutput::Full(dequant),
        );
    }
    let coded = dequantize_block_with_kernels(backend, kernels, params, quant, dequant)?;
    secondary_inverse_transform_prefix_with(backend, kernels, dequant, coded, secondary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitDepth, PlaneId, QuantizerDeltas, ReconError, ac_quantizer, dc_quantizer};

    fn dq_params(tw: usize, th: usize, q: u32, bd: BitDepth) -> DequantBlockParams {
        let d = QuantizerDeltas::default();
        DequantBlockParams {
            dc_quant: dc_quantizer(PlaneId::Y, q, d, bd),
            ac_quant: ac_quantizer(PlaneId::Y, q, d, bd),
            tx_width: tw,
            tx_height: th,
            dq_denom: 1,
            bit_depth: bd,
            qm: None,
        }
    }

    #[test]
    fn reconstruct_zero_dc_prefix_secondary_and_backend_parity() {
        let resv = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let (be, ks) = (resv.backend(), crate::KernelSelection::of(resv));
        for (log2, na, no) in [(2u32, 16usize, 16usize), (6, 1024, 4096)] {
            let tx = InverseTransform2dOuter::resolve(
                0,
                log2,
                log2,
                false,
                false,
                BitDepth::Eight,
                None,
            )
            .unwrap();
            let par = dq_params(1 << log2.min(5), 1 << log2.min(5), 100, BitDepth::Eight);
            let pred: Vec<u8> = (0..no).map(|idx| 100 + (idx as u8 % 11)).collect();
            let (mut dq, mut res, mut out) = (vec![0i32; na], vec![0i32; no], vec![0u8; no]);
            reconstruct_transform_block_residual_with(
                be,
                &pred,
                &vec![0; na],
                &par,
                &tx,
                &mut dq,
                &mut res,
                &mut out,
            )
            .unwrap();
            assert_eq!(out, pred);
            for dc in [200i32, -200] {
                let mut qv = vec![0i32; na];
                qv[0] = dc;
                reconstruct_transform_block_residual_with(
                    be,
                    &vec![128u8; no],
                    &qv,
                    &par,
                    &tx,
                    &mut dq,
                    &mut res,
                    &mut out,
                )
                .unwrap();
                assert!(out.iter().all(|&s| s == out[0]) && (dc > 0) == (out[0] > 128));
            }
        }
        let mut untouched = [7u8; 16];
        let tx2 =
            InverseTransform2dOuter::resolve(0, 2, 2, false, false, BitDepth::Eight, None).unwrap();
        assert!(matches!(
            reconstruct_transform_block_residual_with(
                be,
                &[50u8; 16],
                &[0; 16],
                &dq_params(4, 4, 100, BitDepth::Eight),
                &tx2,
                &mut [0; 8],
                &mut [0; 16],
                &mut untouched
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert_eq!(untouched, [7u8; 16]);
        for (lw, lh, ll) in [(2, 2, false), (2, 2, true), (3, 4, false), (6, 4, false)] {
            let (aw, ah, cnt) = (
                1usize << lw.min(5),
                1usize << lh.min(5),
                1usize << (lw + lh),
            );
            let (par, pred) = (dq_params(aw, ah, 100, BitDepth::Ten), vec![512u16; cnt]);
            for ty in [0, 9, 13] {
                let tx =
                    InverseTransform2dOuter::resolve(ty, lw, lh, false, ll, BitDepth::Ten, None)
                        .unwrap();
                for last in [0, 1, aw + 1, aw * ah - 1] {
                    let mut dense = vec![0i32; aw * ah];
                    for (idx, val) in dense.iter_mut().enumerate().take(last + 1).step_by(3) {
                        *val = 9 - (idx % 19) as i32;
                    }
                    dense[last] = -5;
                    let (mut dq, mut res, mut want, mut got) = (
                        vec![0; aw * ah],
                        vec![0; cnt],
                        vec![0u16; cnt],
                        vec![0u16; cnt],
                    );
                    reconstruct_transform_block_residual_with(
                        be, &pred, &dense, &par, &tx, &mut dq, &mut res, &mut want,
                    )
                    .unwrap();
                    dq.fill(i32::MIN);
                    reconstruct_transform_block_residual_with(
                        be,
                        &pred,
                        &dense[..=last],
                        &par,
                        &tx,
                        &mut dq,
                        &mut res,
                        &mut got,
                    )
                    .unwrap();
                    assert_eq!(got, want);
                }
            }
        }
        let mut seed = 0x9E37_79B9u32;
        let mk_sec = |bw, bh, cnt, transpose, bit_depth| SecondaryInverseTransform {
            w: bw,
            h: bh,
            n: cnt,
            kernel: 1,
            sec_tx_type: 2,
            primary_scan_class: crate::TransformClass::TwoD,
            transpose,
            bit_depth,
        };
        for (bw, bh, cnt) in [(4, 4, 8), (8, 8, 16), (16, 16, 32), (32, 8, 32)] {
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                let par = DequantBlockParams {
                    dq_denom: 2,
                    ..dq_params(bw, bh, 180, bd)
                };
                let sec = mk_sec(bw, bh, cnt, bw == 8, bd);
                let mut quant = vec![0i32; bw * bh];
                for val in &mut quant[..3 * bw] {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    *val = (seed >> 20) as i32 % 300 - 150;
                }
                let (mut fast, mut slow) = (vec![7; bw * bh], vec![0; bw * bh]);
                let len = dequantize_with_secondary_and_backend(
                    be,
                    ks,
                    &par,
                    &quant,
                    Some(&sec),
                    &mut fast,
                )
                .unwrap();
                let coded =
                    crate::dequant_process::dequantize_block(&par, &quant, &mut slow).unwrap();
                let slen = crate::secondary_transform::secondary_inverse_transform_prefix_with(
                    be,
                    crate::KernelSelection::default(),
                    &mut slow,
                    coded,
                    &sec,
                )
                .unwrap();
                assert_eq!(fast[..len], slow[..len]);
                assert!(slow[len..slen].iter().all(|&v| v == 0));
            }
        }
        let par = dq_params(8, 8, 140, BitDepth::Eight);
        let tx =
            InverseTransform2dOuter::resolve(0, 3, 3, false, false, BitDepth::Eight, None).unwrap();
        let pred: Vec<u8> = (0..64).map(|idx| ((idx * 37 + 15) % 251) as u8).collect();
        let quant: Vec<i32> = (0..64)
            .map(|idx| if idx < 16 { ((idx * 23) % 61) - 30 } else { 0 })
            .collect();
        let sec = mk_sec(8, 8, 16, false, BitDepth::Eight);
        let run = |sel| {
            let (mut dq, mut res, mut out) = (vec![0; 64], vec![0; 64], vec![0u8; 64]);
            reconstruct_transform_block_residual_with_secondary_and_backend(
                be,
                sel,
                &pred,
                &quant,
                &par,
                &tx,
                Some(&sec),
                &mut dq,
                &mut res,
                &mut out,
            )
            .unwrap();
            out
        };
        assert_eq!(run(ks), run(crate::KernelSelection::default()));
        let qp = DequantBlockParams {
            qm: Some(crate::QmDequant {
                seg_level: 1,
                plane_is_chroma: false,
                qm_offset: 0,
                user: None,
            }),
            ..par
        };
        let run_dq = |sel, p: &DequantBlockParams, q: &[i32], s| {
            let mut dq = vec![i32::MIN; p.tx_width * p.tx_height];
            let len = dequantize_with_secondary_and_backend(be, sel, p, q, s, &mut dq).unwrap();
            assert!(dq[len..].iter().all(|&v| v == i32::MIN));
            (len, Vec::from(&dq[..len])) // splot-copy-ok: test comparison slice
        };
        for (p, s) in [(&par, None), (&qp, None), (&qp, Some(&sec))] {
            assert_eq!(
                run_dq(ks, p, &quant, s),
                run_dq(crate::KernelSelection::default(), p, &quant, s)
            );
        }
        let p32 = dq_params(32, 4, 140, BitDepth::Ten);
        let q32 = DequantBlockParams { qm: qp.qm, ..p32 };
        let quant32: Vec<i32> = (0..128).map(|idx| ((idx * 29) % 83) - 41).collect();
        for p in [&p32, &q32] {
            for qlen in [33usize, 47, 48, 49] {
                assert_eq!(
                    run_dq(ks, p, &quant32[..qlen], None),
                    run_dq(crate::KernelSelection::default(), p, &quant32[..qlen], None)
                );
            }
        }
    }
}
