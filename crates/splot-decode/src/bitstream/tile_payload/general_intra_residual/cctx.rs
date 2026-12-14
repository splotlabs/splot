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
    [u_blk, v_blk]: [CoeffBlock<'_>; 2],
    [u_len, v_len]: [usize; 2],
    (lw, lh): (u32, u32),
    (qindex, use_ddt, bit_depth): (u32, bool, BitDepth),
) -> Result<[ReconstructBlockSetup; 2], GeneralIntraResidualError> {
    let make = |plane, blk: CoeffBlock<'_>, len| {
        reconstruct_block_setup(
            (len, qindex, plane, bit_depth),
            (lw, lh, u_blk.plane_tx_type()),
            (blk.use_tcq, use_ddt, blk.lossless, None),
        )
    };
    let setups = [
        make(PlaneId::U, u_blk, u_len)?,
        make(PlaneId::V, v_blk, v_len)?,
    ];
    if setups[0].adjusted != setups[1].adjusted || setups[0].samples != setups[1].samples {
        return Err(super::invalid_reconstruction_state_error(
            "CCTX paired transform geometry",
        ));
    }
    Ok(setups)
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_chroma_cctx_pair_with_predictions<T: ReconSample>(
    u_blk: CoeffBlock<'_>,
    u_pred: &[T],
    v_blk: CoeffBlock<'_>,
    v_pred: &[T],
    qindex: u32,
    lw: u32,
    lh: u32,
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
) -> Result<(Vec<T>, Vec<T>), GeneralIntraResidualError> {
    let (mut u_out, mut v_out) = (Vec::new(), Vec::new());
    crate::test_support::with_auto_backend!(b => {
        reconstruct_cctx_pair_vec(b, [u_blk, v_blk], [u_pred, v_pred], qindex, (lw, lh), cctx_type, use_ddt, bit_depth, [&mut u_out, &mut v_out])
    })?;
    Ok((u_out, v_out))
}

#[expect(clippy::too_many_arguments)]
pub fn reconstruct_general_intra_chroma_cctx_pair_into_with(
    backend: SimdBackend,
    u_blk: CoeffBlock<'_>,
    u_pred: &[u16],
    v_blk: CoeffBlock<'_>,
    v_pred: &[u16],
    qindex: u32,
    lw: u32,
    lh: u32,
    cctx_type: usize,
    use_ddt: bool,
    bit_depth: BitDepth,
    u_out: &mut Vec<u16>,
    v_out: &mut Vec<u16>,
) -> Result<(), GeneralIntraResidualError> {
    reconstruct_cctx_pair_vec(
        backend,
        [u_blk, v_blk],
        [u_pred, v_pred],
        qindex,
        (lw, lh),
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
    preds: [&[T]; 2],
    qindex: u32,
    log2_size: (u32, u32),
    cctx_type: usize,
    use_ddt: bool,
    bd: BitDepth,
    [u_out, v_out]: [&mut Vec<T>; 2],
) -> Result<(), GeneralIntraResidualError> {
    let setups = setup_cctx_pair(
        blocks,
        [preds[0].len(), preds[1].len()],
        log2_size,
        (qindex, use_ddt, bd),
    )?;
    u_out.resize(setups[0].samples, T::default());
    v_out.resize(setups[1].samples, T::default());
    with_residual_scratch(|sc| {
        let dequants = dequantize_cctx_pair(
            backend,
            blocks,
            [&setups[0], &setups[1]],
            [&mut sc.dequant, &mut sc.dequant_pair],
            cctx_type,
        )?;
        for ((setup, dequant), (pred, out)) in setups
            .iter()
            .zip(dequants)
            .zip(preds.into_iter().zip([&mut *u_out, &mut *v_out]))
        {
            if let Some(fused) = setup.fused_pre_dequant()
                && fused.add_onto_with(
                    backend,
                    pred,
                    dequant,
                    (None, bd),
                    out,
                    1 << log2_size.0,
                    &mut sc.transform,
                )
            {
                continue;
            }
            let res = &mut sc.residual[..setup.samples];
            inverse_transform_2d_outer_with_scratch_and_backend(
                backend,
                &setup.transform()?,
                dequant,
                res,
                &mut sc.transform[0],
            )?;
            reconstruct_add_residual_with(backend, pred, res, bd, out)?;
        }
        Ok(())
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn add_cctx_pair_residual_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut super::ResidualScratch,
    blocks: [CoeffBlock<'_>; 2],
    (x, y, size): (usize, usize, IntraRectBlockSize),
    qindex: u32,
    cctx_type: usize,
    use_ddt: bool,
    bd: BitDepth,
) -> Result<(), GeneralIntraResidualError> {
    let setups = setup_cctx_pair(
        blocks,
        [size.sample_count(); 2],
        (size.log2_width().into(), size.log2_height().into()),
        (qindex, use_ddt, bd),
    )?;
    let dequants = dequantize_cctx_pair(
        backend,
        blocks,
        [&setups[0], &setups[1]],
        [&mut sc.dequant, &mut sc.dequant_pair],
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
            && fused.add_with(backend, dequant, (None, bd), dst, stride, &mut sc.transform)
        {
            continue;
        }
        let res = &mut sc.residual[..setup.adjusted];
        inverse_transform_2d_outer_adjusted_with(
            backend,
            &setup.transform()?,
            dequant,
            res,
            &mut sc.transform[0],
        )?;
        #[cfg(feature = "block-evidence")]
        if capture {
            super::reconstruct::record_residual(plane, x, y, size, res, true);
        }
        surface.add_adjusted_residual_rect_block_with(backend, plane, x, y, size, res)?;
    }
    Ok(())
}

fn dequantize_cctx_pair<'a>(
    backend: SimdBackend,
    [u_blk, v_blk]: [CoeffBlock<'_>; 2],
    [u_s, v_s]: [&ReconstructBlockSetup; 2],
    [u_out, v_out]: [&'a mut [i32]; 2],
    cctx_type: usize,
) -> Result<[&'a [i32]; 2], GeneralIntraResidualError> {
    let Some(&rot) = cctx_type.checked_sub(1).and_then(|idx| CCTX_MTX.get(idx)) else {
        return Err(super::invalid_reconstruction_state_error("CCTX type"));
    };
    let quant = [coded_quant(u_blk, u_s)?, coded_quant(v_blk, v_s)?];
    let (u_out, v_out) = (&mut u_out[..u_s.adjusted], &mut v_out[..v_s.adjusted]);
    let coded = dequantize_cctx_pair_with(
        backend,
        [&u_s.params, &v_s.params],
        quant,
        rot,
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
                (64, 99, p, BitDepth::Eight),
                (3, 3, DCT_DCT),
                (false, false, false, None),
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
