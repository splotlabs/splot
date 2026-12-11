// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 transform-block reconstruction: the residual chain composition.

use splot_core::simd::SimdBackend;

use crate::dequant_process::{DequantBlockParams, dequantize_block_with};
use crate::inverse_transform_2d_outer::{InverseTransform2dOuter, inverse_transform_2d_outer_with};
use crate::reconstruct::reconstruct_add_residual_with;
use crate::secondary_transform::{
    SecondaryInverseTransform, SecondaryOutput, SecondaryQuant,
    secondary_inverse_transform_prefix_with, secondary_inverse_transform_quant_with,
};
use crate::{ReconSample, Result};

#[cfg(test)]
pub(crate) fn reconstruct_transform_block_residual<T: ReconSample>(
    prediction: &[T],
    quant: &[i32],
    dequant_params: &DequantBlockParams,
    transform: &InverseTransform2dOuter,
    dequant_scratch: &mut [i32],
    residual_scratch: &mut [i32],
    out: &mut [T],
) -> Result<()> {
    reconstruct_transform_block_residual_with(
        crate::test_backend(),
        prediction,
        quant,
        dequant_params,
        transform,
        dequant_scratch,
        residual_scratch,
        out,
    )
}

/// Reconstructs one transform block from its decoded quantized coefficients using `backend`.
#[expect(clippy::too_many_arguments)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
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
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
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
    )?;
    Ok(())
}

/// Runs AV2 § 7.14.4 dequantization of `quant` into `dequant`, then the optional § 7.15.3 secondary inverse transform, using `backend` and `kernels`.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn dequantize_with_secondary_and_backend(
    backend: SimdBackend,
    kernels: crate::KernelSelection,
    params: &DequantBlockParams,
    quant: &[i32],
    secondary: Option<&SecondaryInverseTransform>,
    dequant: &mut [i32],
) -> Result<usize> {
    let Some(secondary) = secondary else {
        return dequantize_block_with(backend, params, quant, dequant);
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
    let coded = dequantize_block_with(backend, params, quant, dequant)?;
    secondary_inverse_transform_prefix_with(backend, kernels, dequant, coded, secondary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitDepth, PlaneId, QuantizerDeltas, ReconError, ac_quantizer, dc_quantizer};

    fn dq_params(tw: usize, th: usize, qindex: u32, bd: BitDepth) -> DequantBlockParams {
        let d = QuantizerDeltas {
            y_dc: 0,
            u_dc: 0,
            v_dc: 0,
            u_ac: 0,
            v_ac: 0,
        };
        DequantBlockParams {
            dc_quant: dc_quantizer(PlaneId::Y, qindex, d, bd),
            ac_quant: ac_quantizer(PlaneId::Y, qindex, d, bd),
            tx_width: tw,
            tx_height: th,
            dq_denom: 1,
            bit_depth: bd,
            qm: None,
        }
    }

    #[test]
    fn reconstruct_zero_dc_prefix_secondary_and_backend_parity() {
        for (log2, n_adj, n_out) in [(2u32, 16usize, 16usize), (6, 1024, 4096)] {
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
            let p = dq_params(1 << log2.min(5), 1 << log2.min(5), 100, BitDepth::Eight);
            let pred: Vec<u8> = (0..n_out).map(|i| 100 + (i as u8 % 11)).collect();
            let (mut dq, mut res, mut out) =
                (vec![0i32; n_adj], vec![0i32; n_out], vec![0u8; n_out]);
            reconstruct_transform_block_residual(
                &pred,
                &vec![0; n_adj],
                &p,
                &tx,
                &mut dq,
                &mut res,
                &mut out,
            )
            .unwrap();
            assert_eq!(out, pred);
            for dc in [200i32, -200] {
                let mut q = vec![0i32; n_adj];
                q[0] = dc;
                reconstruct_transform_block_residual(
                    &vec![128u8; n_out],
                    &q,
                    &p,
                    &tx,
                    &mut dq,
                    &mut res,
                    &mut out,
                )
                .unwrap();
                assert!(
                    out.iter().all(|&s| s == out[0])
                        && if dc > 0 { out[0] > 128 } else { out[0] < 128 }
                );
            }
        }
        let mut out_untouched = [7u8; 16];
        let tx2 =
            InverseTransform2dOuter::resolve(0, 2, 2, false, false, BitDepth::Eight, None).unwrap();
        assert!(matches!(
            reconstruct_transform_block_residual(
                &[50u8; 16],
                &[0; 16],
                &dq_params(4, 4, 100, BitDepth::Eight),
                &tx2,
                &mut [0; 8],
                &mut [0; 16],
                &mut out_untouched
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert_eq!(out_untouched, [7u8; 16]);

        for (lw, lh, lossless) in [
            (2, 2, false),
            (2, 2, true),
            (3, 4, false),
            (5, 5, false),
            (6, 4, false),
        ] {
            let (aw, ah, samples) = (
                1usize << lw.min(5),
                1usize << lh.min(5),
                1usize << (lw + lh),
            );
            let p = dq_params(aw, ah, 100, BitDepth::Ten);
            let pred = vec![512u16; samples];
            for tx_type in [0, 9, 10, 13] {
                let tx = InverseTransform2dOuter::resolve(
                    tx_type,
                    lw,
                    lh,
                    false,
                    lossless,
                    BitDepth::Ten,
                    None,
                )
                .unwrap();
                for last in [0, 1, aw + 1, aw * ah / 2, aw * ah - 1] {
                    let mut dense = vec![0i32; aw * ah];
                    for (i, s) in dense.iter_mut().enumerate().take(last + 1).step_by(3) {
                        *s = 9 - (i % 19) as i32;
                    }
                    dense[last] = -5;
                    let (mut dq, mut res, mut want, mut got) = (
                        vec![0; aw * ah],
                        vec![0; samples],
                        vec![0u16; samples],
                        vec![0u16; samples],
                    );
                    reconstruct_transform_block_residual(
                        &pred, &dense, &p, &tx, &mut dq, &mut res, &mut want,
                    )
                    .unwrap();
                    dq.fill(i32::MIN);
                    reconstruct_transform_block_residual(
                        &pred,
                        &dense[..=last],
                        &p,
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
        for (w, h, n) in [(4, 4, 8), (8, 8, 16), (16, 16, 32), (32, 8, 32), (4, 16, 8)] {
            for bd in [BitDepth::Eight, BitDepth::Ten] {
                for (kernel, transpose) in [(0, false), (3, true)] {
                    let p = DequantBlockParams {
                        dq_denom: 2,
                        ..dq_params(w, h, 180, bd)
                    };
                    let sec = SecondaryInverseTransform {
                        w,
                        h,
                        n,
                        kernel,
                        sec_tx_type: 2,
                        primary_scan_class: crate::TransformClass::TwoD,
                        transpose,
                        bit_depth: bd,
                    };
                    let mut quant = vec![0i32; w * h];
                    for v in &mut quant[..3 * w] {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        *v = (seed >> 20) as i32 % 300 - 150;
                    }
                    let (mut fast, mut slow) = (vec![7; w * h], vec![0; w * h]);
                    let len = dequantize_with_secondary_and_backend(
                        crate::test_backend(),
                        crate::KernelSelection::default(),
                        &p,
                        &quant,
                        Some(&sec),
                        &mut fast,
                    )
                    .unwrap();
                    let coded =
                        crate::dequant_process::dequantize_block(&p, &quant, &mut slow).unwrap();
                    let slen = crate::secondary_transform::secondary_inverse_transform_prefix_with(
                        crate::test_backend(),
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
        }

        let resolved =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let (backend, kernels) = (resolved.backend(), crate::KernelSelection::of(resolved));
        let p = dq_params(8, 8, 140, BitDepth::Eight);
        let tx =
            InverseTransform2dOuter::resolve(0, 3, 3, false, false, BitDepth::Eight, None).unwrap();
        let pred: Vec<u8> = (0..64).map(|i| ((i * 37 + 15) % 251) as u8).collect();
        let quant: Vec<i32> = (0..64)
            .map(|i| if i < 16 { ((i * 23) % 61) - 30 } else { 0 })
            .collect();
        let sec = SecondaryInverseTransform {
            w: 8,
            h: 8,
            n: 16,
            kernel: 1,
            sec_tx_type: 2,
            primary_scan_class: crate::TransformClass::TwoD,
            transpose: false,
            bit_depth: BitDepth::Eight,
        };
        let (mut da, mut ra, mut oa, mut db, mut rb, mut ob) = (
            vec![0; 64],
            vec![0; 64],
            vec![0u8; 64],
            vec![0; 64],
            vec![0; 64],
            vec![0u8; 64],
        );
        reconstruct_transform_block_residual_with_secondary_and_backend(
            crate::test_backend(),
            crate::KernelSelection::default(),
            &pred,
            &quant,
            &p,
            &tx,
            Some(&sec),
            &mut da,
            &mut ra,
            &mut oa,
        )
        .unwrap();
        reconstruct_transform_block_residual_with_secondary_and_backend(
            backend,
            kernels,
            &pred,
            &quant,
            &p,
            &tx,
            Some(&sec),
            &mut db,
            &mut rb,
            &mut ob,
        )
        .unwrap();
        assert_eq!(ob, oa);
        let qp = DequantBlockParams {
            qm: Some(crate::QmDequant {
                seg_level: 1,
                plane_is_chroma: false,
                qm_offset: 0,
                user: None,
            }),
            ..p
        };
        let la = dequantize_with_secondary_and_backend(
            crate::test_backend(),
            crate::KernelSelection::default(),
            &qp,
            &quant,
            Some(&sec),
            &mut da,
        )
        .unwrap();
        let lb = dequantize_with_secondary_and_backend(
            backend,
            kernels,
            &qp,
            &quant,
            Some(&sec),
            &mut db,
        )
        .unwrap();
        assert_eq!((lb, &db[..lb]), (la, &da[..la]));
    }
}
