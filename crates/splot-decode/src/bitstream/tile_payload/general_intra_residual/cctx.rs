// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Cross-chroma transform reconstruction helpers.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CCTX_MTX, CurrentFrameSurface, IntraRectBlockSize, PlaneId, ReconSample,
    dequantize_cctx_pair_with, inverse_transform_2d_outer_adjusted_with,
    inverse_transform_2d_outer_with_scratch_and_backend, reconstruct_add_residual_with,
};

use super::reconstruct::{ReconstructBlockSetup, check_dense_len, reconstruct_block_setup};
use super::{CoeffBlock, GeneralIntraResidualError, with_residual_scratch};

#[inline]
fn setup_cctx_pair(
    [u_block, v_block]: [CoeffBlock<'_>; 2],
    [u_len, v_len]: [usize; 2],
    (log2_width, log2_height): (u32, u32),
    (qindex, use_ddt, bit_depth): (u32, bool, BitDepth),
) -> Result<[ReconstructBlockSetup; 2], GeneralIntraResidualError> {
    let make = |plane, block: CoeffBlock<'_>, len| {
        reconstruct_block_setup(
            len,
            qindex,
            plane,
            log2_width,
            log2_height,
            u_block.plane_tx_type(),
            block.use_tcq,
            use_ddt,
            block.lossless,
            None,
            bit_depth,
        )
    };
    let setups = [
        make(PlaneId::U, u_block, u_len)?,
        make(PlaneId::V, v_block, v_len)?,
    ];
    if setups[0].adjusted != setups[1].adjusted || setups[0].samples != setups[1].samples {
        return Err(GeneralIntraResidualError::InvalidReconstructionState {
            context: "CCTX paired transform geometry",
        });
    }
    Ok(setups)
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_chroma_cctx_pair_with_predictions<T: ReconSample>(
    u_block: CoeffBlock<'_>,
    u_prediction: &[T],
    v_block: CoeffBlock<'_>,
    v_prediction: &[T],
    qindex: u32,
    log2_width: u32,
    log2_height: u32,
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
) -> Result<(Vec<T>, Vec<T>), GeneralIntraResidualError> {
    let (mut u_out, mut v_out) = (Vec::new(), Vec::new());
    crate::test_support::with_auto_backend!(backend => {
        reconstruct_cctx_pair_vec(
            backend, [u_block, v_block], [u_prediction, v_prediction],
            qindex, (log2_width, log2_height), cctx_type, use_ddt, bit_depth,
            [&mut u_out, &mut v_out],
        )
    })?;
    Ok((u_out, v_out))
}

#[expect(clippy::too_many_arguments)]
pub fn reconstruct_general_intra_chroma_cctx_pair_into_with(
    backend: SimdBackend,
    u_block: CoeffBlock<'_>,
    u_prediction: &[u16],
    v_block: CoeffBlock<'_>,
    v_prediction: &[u16],
    qindex: u32,
    log2_width: u32,
    log2_height: u32,
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
    u_out: &mut Vec<u16>,
    v_out: &mut Vec<u16>,
) -> Result<(), GeneralIntraResidualError> {
    reconstruct_cctx_pair_vec(
        backend,
        [u_block, v_block],
        [u_prediction, v_prediction],
        qindex,
        (log2_width, log2_height),
        cctx_type,
        use_ddt,
        bit_depth,
        [u_out, v_out],
    )
}

#[expect(clippy::too_many_arguments)]
fn reconstruct_cctx_pair_vec<T: ReconSample>(
    backend: SimdBackend,
    blocks: [CoeffBlock<'_>; 2],
    predictions: [&[T]; 2],
    qindex: u32,
    (log2_width, log2_height): (u32, u32),
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
    outs: [&mut Vec<T>; 2],
) -> Result<(), GeneralIntraResidualError> {
    let setups = setup_cctx_pair(
        blocks,
        [predictions[0].len(), predictions[1].len()],
        (log2_width, log2_height),
        (qindex, use_ddt, bit_depth),
    )?;
    let [u_out, v_out] = outs;
    u_out.resize(setups[0].samples, T::default());
    v_out.resize(setups[1].samples, T::default());
    with_residual_scratch(|scratch| {
        let dequants = dequantize_cctx_pair(
            backend,
            blocks,
            [&setups[0], &setups[1]],
            [&mut scratch.dequant, &mut scratch.dequant_pair],
            cctx_type,
        )?;
        for ((setup, dequant), (prediction, out)) in setups
            .iter()
            .zip(dequants)
            .zip(predictions.into_iter().zip([&mut *u_out, &mut *v_out]))
        {
            if let Some(fused) = setup.fused_pre_dequant()
                && fused.add_onto_with(
                    backend,
                    prediction,
                    dequant,
                    (None, bit_depth),
                    out,
                    1 << log2_width,
                    &mut scratch.transform,
                )
            {
                continue;
            }
            let residual = &mut scratch.residual[..setup.samples];
            inverse_transform_2d_outer_with_scratch_and_backend(
                backend,
                &setup.transform()?,
                dequant,
                residual,
                &mut scratch.transform[0],
            )?;
            reconstruct_add_residual_with(backend, prediction, residual, bit_depth, out)?;
        }
        Ok::<(), GeneralIntraResidualError>(())
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn add_cctx_pair_residual_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut CurrentFrameSurface<'_, '_, T>,
    scratch: &mut super::ResidualScratch,
    blocks: [CoeffBlock<'_>; 2],
    (x, y, size): (usize, usize, IntraRectBlockSize),
    qindex: u32,
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
) -> Result<(), GeneralIntraResidualError> {
    let setups = setup_cctx_pair(
        blocks,
        [size.sample_count(); 2],
        (size.log2_width().into(), size.log2_height().into()),
        (qindex, use_ddt, bit_depth),
    )?;
    let dequants = dequantize_cctx_pair(
        backend,
        blocks,
        [&setups[0], &setups[1]],
        [&mut scratch.dequant, &mut scratch.dequant_pair],
        cctx_type,
    )?;
    for ((plane, setup), dequant) in [PlaneId::U, PlaneId::V]
        .into_iter()
        .zip(&setups)
        .zip(dequants)
    {
        #[cfg(feature = "block-evidence")]
        let capture = super::reconstruct::capture_residual(plane, x, y, size);
        if let Some(fused) = residual_capture_path!(
            setup.fused_pre_dequant(),
            setup.fused_pre_dequant().filter(|_| !capture)
        ) && let Some((dst, stride)) = surface.residual_rect_mut(plane, x, y, size)?
            && fused.add_with(
                backend,
                dequant,
                (None, bit_depth),
                dst,
                stride,
                &mut scratch.transform,
            )
        {
            continue;
        }
        let residual = &mut scratch.residual[..setup.adjusted];
        inverse_transform_2d_outer_adjusted_with(
            backend,
            &setup.transform()?,
            dequant,
            residual,
            &mut scratch.transform[0],
        )?;
        #[cfg(feature = "block-evidence")]
        if capture {
            super::reconstruct::record_residual(plane, x, y, size, residual, true);
        }
        surface.add_adjusted_residual_rect_block_with(backend, plane, x, y, size, residual)?;
    }
    Ok(())
}

fn dequantize_cctx_pair<'a>(
    backend: SimdBackend,
    [u, v]: [CoeffBlock<'_>; 2],
    [u_setup, v_setup]: [&ReconstructBlockSetup; 2],
    [u_out, v_out]: [&'a mut [i32]; 2],
    cctx_type: usize,
) -> Result<[&'a [i32]; 2], GeneralIntraResidualError> {
    let Some(&rotation) = cctx_type
        .checked_sub(1)
        .and_then(|angle| CCTX_MTX.get(angle))
    else {
        return Err(GeneralIntraResidualError::InvalidReconstructionState {
            context: "CCTX type",
        });
    };
    let quant = [coded_quant(u, u_setup)?, coded_quant(v, v_setup)?];
    let (u_out, v_out) = (
        &mut u_out[..u_setup.adjusted],
        &mut v_out[..v_setup.adjusted],
    );
    let coded = dequantize_cctx_pair_with(
        backend,
        [&u_setup.params, &v_setup.params],
        quant,
        rotation,
        [&mut *u_out, &mut *v_out],
    )?;
    Ok([&u_out[..coded], &v_out[..coded]])
}

fn coded_quant<'a>(
    block: CoeffBlock<'a>,
    setup: &ReconstructBlockSetup,
) -> Result<&'a [i32], GeneralIntraResidualError> {
    if block.eob == 0 {
        return Ok(&[]);
    }
    check_dense_len(block, setup)?;
    Ok(block.quant)
}

#[cfg(test)]
mod tests {
    use super::super::{DCT_DCT, LumaCoeffBlock};
    use super::*;

    fn setups() -> [ReconstructBlockSetup; 2] {
        [PlaneId::U, PlaneId::V].map(|p| {
            reconstruct_block_setup(
                64,
                99,
                p,
                3,
                3,
                DCT_DCT,
                false,
                false,
                false,
                None,
                BitDepth::Eight,
            )
            .unwrap()
        })
    }

    fn block(eob: u16, len: usize) -> LumaCoeffBlock {
        LumaCoeffBlock {
            eob,
            quant_len: len as u16,
            zero_tail: (64 - len) as u16,
            ..LumaCoeffBlock::empty(DCT_DCT, false)
        }
    }

    #[test]
    fn cctx_pair_rotates_and_validates_blocks() {
        let quant = [3, -7, 5, 2, -2, 5, 11, 9, 1];
        let s = setups();
        let params = [&s[0].params, &s[1].params];
        for (u_len, v_len) in [(0, 0), (0, 9), (9, 0), (9, 4), (4, 9), (9, 9)] {
            for (u_eob, v_eob) in [(1, 1), (0, 1), (1, 0)] {
                let coded = [(u_eob, u_len), (v_eob, v_len)]
                    .map(|(eob, len)| &quant[..if eob == 0 { 0 } else { len }]);
                let (mut wu, mut wv, mut au, mut av) = (
                    [i32::MAX; 64],
                    [i32::MIN; 64],
                    [i32::MAX; 64],
                    [i32::MIN; 64],
                );
                let (written, got) = crate::test_support::with_auto_backend!(b => (
                    dequantize_cctx_pair_with(b, params, coded, CCTX_MTX[4], [&mut wu, &mut wv]).unwrap(),
                    dequantize_cctx_pair(b, [block(u_eob, u_len).view(&quant[..u_len]), block(v_eob, v_len).view(&quant[..v_len])], [&s[0], &s[1]], [&mut au, &mut av], 5).unwrap(),
                ));
                assert_eq!(got, [&wu[..written], &wv[..written]]);
                assert_eq!((au, av), (wu, wv));
            }
        }
        let (mut u, mut v) = ([7; 64], [9; 64]);
        for bad in [0, 7] {
            let res = crate::test_support::with_auto_backend!(b => dequantize_cctx_pair(b, [block(1, 4).view(&quant[..4]); 2], [&s[0], &s[1]], [&mut u, &mut v], bad));
            assert!(matches!(
                res,
                Err(GeneralIntraResidualError::InvalidReconstructionState {
                    context: "CCTX type"
                })
            ));
        }
        let short = LumaCoeffBlock {
            zero_tail: 59,
            ..block(1, 4)
        };
        let res = crate::test_support::with_auto_backend!(b => dequantize_cctx_pair(b, [block(1, 4).view(&quant[..4]), short.view(&quant[..4])], [&s[0], &s[1]], [&mut u, &mut v], 1));
        assert!(matches!(
            res,
            Err(GeneralIntraResidualError::QuantLength {
                expected: 64,
                actual: 63
            })
        ));
        assert_eq!((u, v), ([7; 64], [9; 64]));
    }
}
