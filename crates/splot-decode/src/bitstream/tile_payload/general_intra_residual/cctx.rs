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
    sc: &mut super::ResidualScratch,
    [u_blk, v_blk]: [CoeffBlock<'_>; 2],
    [u_len, v_len]: [usize; 2],
    (lw, lh): (u32, u32),
    (qindex, use_ddt, bit_depth): (u32, bool, BitDepth),
) -> Result<[ReconstructBlockSetup; 2], GeneralIntraResidualError> {
    let u = reconstruct_block_setup(
        Some(sc),
        (u_len, qindex, PlaneId::U, bit_depth),
        (lw, lh, u_blk.plane_tx_type()),
        (u_blk.use_tcq, use_ddt, u_blk.lossless, None),
    )?;
    let v = reconstruct_block_setup(
        Some(sc),
        (v_len, qindex, PlaneId::V, bit_depth),
        (lw, lh, u_blk.plane_tx_type()),
        (v_blk.use_tcq, use_ddt, v_blk.lossless, None),
    )?;
    let setups = [u, v];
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
    with_residual_scratch(|sc| {
        let setups = setup_cctx_pair(
            sc,
            blocks,
            [preds[0].len(), preds[1].len()],
            log2_size,
            (qindex, use_ddt, bd),
        )?;
        u_out.resize(setups[0].samples, T::default());
        v_out.resize(setups[1].samples, T::default());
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
        sc,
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

    macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

    fn block(eob: u16, len: usize, tail: u16) -> LumaCoeffBlock {
        let mut b = LumaCoeffBlock::empty(DCT_DCT, false);
        (b.eob, b.quant_len, b.zero_tail) = (eob, len as u16, tail);
        b
    }

    #[test]
    fn cctx_pair_rotates_and_validates_blocks() {
        let quant = [3, -7, 5, 2, -2, 5, 11, 9, 1];
        let setups = [PlaneId::U, PlaneId::V].map(|plane| {
            reconstruct_block_setup(
                None,
                (64, 99, plane, BitDepth::Eight),
                (3, 3, DCT_DCT),
                (false, false, false, None),
            )
            .unwrap()
        });
        let (ps, ss) = (
            [&setups[0].params, &setups[1].params],
            [&setups[0], &setups[1]],
        );
        for (ul, vl) in [(0, 0), (0, 9), (9, 0), (9, 4), (4, 9), (9, 9)] {
            for (u_eob, v_eob) in [(1, 1), (0, 1), (1, 0)] {
                let coded = [(u_eob, ul), (v_eob, vl)]
                    .map(|(eob, len)| &quant[..if eob == 0 { 0 } else { len }]);
                let (mut wu, mut wv) = ([i32::MAX; 64], [i32::MIN; 64]);
                let (mut au, mut av) = ([i32::MAX; 64], [i32::MIN; 64]);
                let (bu, bv) = (
                    block(u_eob, ul, (64 - ul) as u16),
                    block(v_eob, vl, (64 - vl) as u16),
                );
                let blks = [bu.view(&quant[..ul]), bv.view(&quant[..vl])];
                let (width, got) = crate::test_support::with_auto_backend!(bk => (
                    dequantize_cctx_pair_with(bk, ps, coded, CCTX_MTX[4], [&mut wu, &mut wv]).unwrap(),
                    dequantize_cctx_pair(bk, blks, ss, [&mut au, &mut av], 5).unwrap(),
                ));
                ok! { got == [&wu[..width], &wv[..width]] && (au, av) == (wu, wv); }
            }
        }
        let (mut out_u, mut out_v) = ([7; 64], [9; 64]);
        for bad in [0, 7] {
            let res = crate::test_support::with_auto_backend!(bk => dequantize_cctx_pair(bk, [block(1, 4, 60).view(&quant[..4]); 2], ss, [&mut out_u, &mut out_v], bad));
            ok! { matches!(res, Err(GeneralIntraResidualError::InvalidReconstructionState { context: "CCTX type" })); }
        }
        let res = crate::test_support::with_auto_backend!(bk => dequantize_cctx_pair(bk, [block(1, 4, 60).view(&quant[..4]), block(1, 4, 59).view(&quant[..4])], ss, [&mut out_u, &mut out_v], 1));
        ok! { matches!(res, Err(GeneralIntraResidualError::QuantLength { expected: 64, actual: 63 })); (out_u, out_v) == ([7; 64], [9; 64]); }
    }
}
