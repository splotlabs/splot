// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared transform-block reconstruction setup and unified in-place/buffered residual addition.

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};
use splot_core::simd::SimdBackend;
use splot_recon::math::round2_i32;
use splot_recon::{
    BitDepth, CurrentFrameSurface, DequantBlockParams, DpcmDirection, FlatDequant,
    IntraRectBlockSize, InverseTransform2dOuter, InverseTransformAdd, KernelSelection, PlaneId,
    ReconError, ReconSample, SecondaryInverseTransform, SecondaryQuant, TransformClass,
    coefficient_scan_slice, dequant_coefficient, dequantize_with_secondary_and_backend,
    secondary_inverse_transform_scan_with, tx_class,
};

use super::{
    ADST_ADST, CoeffBlock, D67_PRED, D157_PRED, DCT_DCT, GeneralIntraResidualError as E, H_PRED,
    IST_4X4_HEIGHT, IST_8X8_HEIGHT, IST_8X8_HEIGHT_RED, LumaTransformTypeContext, QuantizerContext,
    ResidualScratch, SMOOTH_H_PRED, directional_intra_dir, intra_secondary_transform_kernel,
    invalid_reconstruction_state_error,
};

type Res<T> = Result<T, E>;

pub_structs! {
    pub(super) struct ReconstructBlockSetup {
        pub(super) adjusted: usize, pub(super) samples: usize, pub(super) params: DequantBlockParams,
        resolve: (usize, u32, u32, bool, bool, Option<DpcmDirection>),
    }
}
/// Position, size and quantizer selection of one transform block.
#[derive(Clone, Copy)]
pub(crate) struct BlockTarget {
    pub(crate) plane_id: PlaneId,
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) size: IntraRectBlockSize,
    pub(crate) qindex: u32,
    pub(crate) use_tcq: bool,
    pub(crate) use_ddt: bool,
    pub(crate) luma_context: Option<LumaTransformTypeContext>,
    pub(crate) dpcm: Option<DpcmDirection>,
    pub(crate) bit_depth: BitDepth,
}
impl BlockTarget {
    const fn quantizer_plane_and_dpcm(&self) -> (PlaneId, Option<DpcmDirection>) {
        match self.luma_context {
            Some(ctx) => (PlaneId::Y, ctx.dpcm),
            None => (self.plane_id, self.dpcm),
        }
    }
}
impl ReconstructBlockSetup {
    crate_getters! {
        pub(super) fn transform(&self) -> splot_recon::Result<InverseTransform2dOuter> {
            let (tx, lw, lh, ddt, ll, dpcm) = self.resolve;
            InverseTransform2dOuter::resolve(tx, lw, lh, ddt, ll, self.params.bit_depth, dpcm)
        }
        pub(super) fn fused_pre_dequant(&self) -> Option<&'static InverseTransformAdd> {
            let (tx, lw, lh, ddt, ll, dpcm) = self.resolve;
            (!ll && dpcm.is_none()).then(|| InverseTransformAdd::new(tx, lw, lh, ddt)).flatten()
        }
    }
}

pub fn resolve_secondary_inverse_transform(
    block: CoeffBlock<'_>,
    lw: u32,
    lh: u32,
    bit_depth: BitDepth,
    luma_ctx: Option<LumaTransformTypeContext>,
) -> Res<Option<SecondaryInverseTransform>> {
    let Some(ist) = block.tool.ist().filter(|i| i.sec_tx_type != 0) else {
        return Ok(None);
    };
    if !(2..=6).contains(&lw) || !(2..=6).contains(&lh) {
        return Err(invalid_reconstruction_state_error(
            "intra IST transform shape",
        ));
    }
    let (tx_w, tx_h) = (1usize << lw, 1usize << lh);
    let (w, h) = (tx_w.min(32), tx_h.min(32));
    let n = if w < 8 || h < 8 {
        IST_4X4_HEIGHT
    } else if (tx_w == 8 && tx_h == 8) || block.plane_tx_type() == ADST_ADST {
        IST_8X8_HEIGHT_RED
    } else {
        IST_8X8_HEIGHT
    };
    let (kernel, transpose) = if let Some(ctx) = luma_ctx {
        let mps = ist
            .most_probable_stx_set
            .ok_or_else(|| invalid_reconstruction_state_error("active intra IST set"))?;
        let mode = directional_intra_dir(ctx, (tx_w, tx_h), "intra IST")?;
        (
            intra_secondary_transform_kernel(mode, block.plane_tx_type(), mps.into(), tx_w, tx_h)?,
            matches!(mode, H_PRED | D157_PRED | D67_PRED | SMOOTH_H_PRED),
        )
    } else {
        if block.plane_tx_type() != DCT_DCT
            || tx_w < 16
            || tx_h < 16
            || ist.most_probable_stx_set.is_some()
        {
            return Err(invalid_reconstruction_state_error("inter IST context"));
        }
        (0, false)
    };
    Ok(Some(SecondaryInverseTransform {
        w,
        h,
        n: if block.eob() == 0 {
            n
        } else {
            n.min(block.eob())
        },
        kernel,
        sec_tx_type: ist.sec_tx_type.into(),
        primary_scan_class: tx_class(block.plane_tx_type()),
        transpose,
        bit_depth,
    }))
}

/// Adds the residual of `block` to the prediction stored at `target`.
#[inline]
pub(crate) fn add_coeff_block_residual_with<T: ReconSample>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut ResidualScratch,
    quantizer: &mut super::QuantizerContext,
    block: CoeffBlock<'_>,
    target: &BlockTarget,
) -> Res<()> {
    let BlockTarget {
        x,
        y,
        size,
        bit_depth,
        ..
    } = *target;
    let (plane, dpcm) = target.quantizer_plane_and_dpcm();
    #[cfg(feature = "block-evidence")]
    let capture = capture_residual(target.plane_id, x, y, size);
    let allow_fused = !block.lossless() && dpcm.is_none();
    if residual_capture_path!(allow_fused, !capture && allow_fused)
        && let Some(fused) = fused_transform(quantizer, block, size, plane, target.use_ddt)
    {
        let (dc_q, ac_q) = quantizer.quantizers(plane, target.qindex, bit_depth);
        let denom = dq_denom(
            size.sample_count(),
            target.use_tcq && block.use_tcq(),
            block.plane_tx_type(),
        );
        if block.tool.has_secondary() {
            if add_secondary_residual(backend, sink, sc, block, target, fused, (dc_q, ac_q, denom))?
            {
                return Ok(());
            }
        } else if let Some(flat) = FlatDequant::new(dc_q, ac_q, denom)
            && let kernels = sink.kernels()
            && let Some((dst, stride)) = sink.residual_rect_mut(target.plane_id, x, y, size)?
            && fused.add_with_kernels(
                backend,
                kernels,
                block.quant,
                (Some(flat), bit_depth),
                dst,
                stride,
                &mut sc.transform,
            )
        {
            return Ok(());
        }
    }
    add_buffered_residual(
        backend,
        sink,
        sc,
        quantizer,
        block,
        target,
        #[cfg(feature = "block-evidence")]
        capture,
    )
}

/// `add_coeff_block_residual_with` for a block that needs the whole residual in a buffer.
#[inline(never)]
fn add_buffered_residual<T: ReconSample>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut ResidualScratch,
    quantizer: &mut super::QuantizerContext,
    block: CoeffBlock<'_>,
    target: &BlockTarget,
    #[cfg(feature = "block-evidence")] capture: bool,
) -> Res<()> {
    let BlockTarget {
        plane_id,
        x,
        y,
        size,
        qindex,
        bit_depth,
        ..
    } = *target;
    let (quant_plane, dpcm) = target.quantizer_plane_and_dpcm();
    let (lw, lh) = (size.log2_width().into(), size.log2_height().into());
    let sec = resolve_secondary_inverse_transform(block, lw, lh, bit_depth, target.luma_context)?;
    let setup = reconstruct_block_setup_with(
        quantizer,
        (qindex, quant_plane, bit_depth),
        (lw, lh, block.plane_tx_type()),
        (
            target.use_tcq && block.use_tcq(),
            target.use_ddt,
            block.lossless(),
            dpcm,
        ),
    );
    check_dense_len(block, &setup)?;
    let dc_only = block.eob == 1
        && block.plane_tx_type() == DCT_DCT
        && !block.lossless()
        && dpcm.is_none()
        && sec.is_none()
        && setup.params.qm.is_none();
    if residual_capture_path!(dc_only, !capture && dc_only) {
        let res = dct_dc_residual(
            block.quant.first().copied().unwrap_or(0),
            &setup,
            setup.transform()?,
        );
        return Ok(sink.add_constant_residual_rect_block_with(backend, plane_id, x, y, size, res)?);
    }
    let res = block_residual(
        backend,
        sink.kernels(),
        block,
        &setup,
        sec.as_ref(),
        sc,
        #[cfg(feature = "block-evidence")]
        capture.then_some((plane_id, x, y, qindex)),
    )?;
    #[cfg(feature = "block-evidence")]
    if capture {
        record_residual(plane_id, x, y, size, res);
    }
    Ok(sink.add_adjusted_residual_rect_block_with(backend, plane_id, x, y, size, res)?)
}

crate_getters! {
    fn dq_denom(pels: usize, use_tcq: bool, tx: usize) -> u32 => 1 << (u32::from(pels > 256) + u32::from(pels > 1024) + u32::from(use_tcq && tx_class(tx) == TransformClass::TwoD));
    #[cfg(feature = "block-evidence")]
    pub(super) fn capture_residual(plane: PlaneId, x: usize, y: usize, size: IntraRectBlockSize) -> bool => stages::captures_block(plane, stages::block_rect(x, y, size));
    pub(super) fn check_dense_len(block: CoeffBlock<'_>, setup: &ReconstructBlockSetup) -> Res<()> => if block.dense_len() != setup.adjusted { Err(E::QuantLength { expected: setup.adjusted, actual: block.dense_len() }) } else { Ok(()) };
}

#[inline(never)]
fn add_secondary_residual<T: ReconSample>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    target: &BlockTarget,
    fused: &InverseTransformAdd,
    quantizers: (u32, u32, u32),
) -> Res<bool> {
    let (kernels, size) = (sink.kernels(), target.size);
    let resolved = resolve_secondary_inverse_transform(
        block,
        size.log2_width().into(),
        size.log2_height().into(),
        target.bit_depth,
        target.luma_context,
    );
    let Ok(Some(sec)) = &resolved else {
        return resolved.map(|_| false);
    };
    let Some(dst) = sink.residual_rect_mut(target.plane_id, target.x, target.y, size)? else {
        return Ok(false);
    };
    let quant = if block.scan_order() {
        SecondaryQuant::Scan(block.quant)
    } else {
        SecondaryQuant::Raster(block.quant)
    };
    Ok(fused.add_secondary_quant_with(
        backend,
        kernels,
        (quantizers, sec),
        quant,
        &mut sc.dequant[..size.width().min(32) * size.height().min(32)],
        dst,
        &mut sc.transform,
    )?)
}

#[inline]
fn fused_transform(
    quantizer: &QuantizerContext,
    block: CoeffBlock<'_>,
    bs: IntraRectBlockSize,
    plane_id: PlaneId,
    use_ddt: bool,
) -> Option<&'static InverseTransformAdd> {
    let tx = block.plane_tx_type();
    let fused =
        InverseTransformAdd::new(tx, bs.log2_width().into(), bs.log2_height().into(), use_ddt)?;
    let (w, h) = (bs.width().min(32), bs.height().min(32));
    (block.dense_len() == w * h && quantizer.block_qm_level(plane_id, tx, w, h).is_none())
        .then_some(fused)
}

fn raster_quant<'a>(
    block: CoeffBlock<'a>,
    params: &DequantBlockParams,
    scratch: &'a mut [i32],
) -> splot_recon::Result<&'a [i32]> {
    if !block.scan_order() {
        return Ok(block.quant);
    }
    let err = ReconError::BufferLengthMismatch {
        expected: 0,
        actual: 0,
    };
    let scan = coefficient_scan_slice(
        params.tx_width,
        params.tx_height,
        tx_class(block.plane_tx_type()),
    )?;
    let scan = scan.get(..block.quant.len()).ok_or(err)?;
    let raster = scratch
        .get_mut(..scan.iter().max().map_or(0, |&p| usize::from(p) + 1))
        .ok_or(err)?;
    raster.fill(0);
    for (&pos, &val) in scan.iter().zip(block.quant) {
        raster[usize::from(pos)] = val;
    }
    Ok(raster)
}

fn block_residual<'s>(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: CoeffBlock<'_>,
    setup: &ReconstructBlockSetup,
    sec: Option<&SecondaryInverseTransform>,
    sc: &'s mut ResidualScratch,
    #[cfg(feature = "block-evidence")] capture: Option<(PlaneId, usize, usize, u32)>,
) -> splot_recon::Result<&'s [i32]> {
    let (dequant, p) = (&mut sc.dequant[..setup.adjusted], &setup.params);
    let coded = if block.scan_order()
        && p.qm.is_none()
        && let Some(s) = sec
        && (p.tx_width, p.tx_height) == (s.w, s.h)
    {
        secondary_inverse_transform_scan_with(
            backend,
            kernels,
            &block.quant[..block.quant.len().min(s.n)],
            (p.dc_quant, p.ac_quant, p.dq_denom),
            s,
            dequant,
        )?
    } else {
        let q = raster_quant(block, p, &mut sc.dequant_pair)?;
        dequantize_with_secondary_and_backend(backend, kernels, p, q, sec, dequant)?
    };
    let transform = setup.transform()?;
    #[cfg(feature = "block-evidence")]
    if let Some((PlaneId::Y, x, y, qindex)) = capture
        && sec.is_none()
        && !block.scan_order()
        && setup.params.qm.is_none()
        && setup.adjusted == setup.samples
        && let Ok(area) =
            splot_recon::PlaneRect::new(x, y, setup.params.tx_width, setup.params.tx_height)
    {
        let residual = &mut sc.residual[..setup.samples];
        let mut observed = false;
        stages::selection(DecodeStage::Residual, |s| {
            if s.plane != PlaneId::Y || !s.inside(area) {
                return;
            }
            let (dx, dy) = (s.point.x() - x, s.point.y() - y);
            dequant[coded..].fill(0);
            if let Some(weights) = transform.inverse_dct_with_rows(
                backend,
                dequant,
                residual,
                &mut sc.dequant_pair,
                dx,
                dy,
            ) {
                let result = residual[dy * area.width() + dx];
                s.dct(
                    area,
                    block,
                    (qindex, &setup.params),
                    transform,
                    &weights,
                    (dequant, &sc.dequant_pair, result),
                );
                observed = true;
            }
        });
        if observed {
            return Ok(&sc.residual[..setup.samples]);
        }
    }
    let res = &mut sc.residual[..setup.adjusted];
    splot_recon::inverse_transform_2d_outer_adjusted_with_kernels(
        backend,
        kernels,
        &transform,
        &dequant[..coded],
        res,
        &mut sc.dequant_pair,
    )?;
    Ok(res)
}

#[cfg(feature = "block-evidence")]
pub(super) fn record_residual(
    plane: PlaneId,
    x: usize,
    y: usize,
    size: IntraRectBlockSize,
    res: &[i32],
) {
    let (w, sx, sy) = (
        size.width(),
        usize::from(size.width() == 64),
        usize::from(size.height() == 64),
    );
    stages::transform_samples(
        DecodeStage::Residual,
        plane,
        stages::block_rect(x, y, size),
        true,
        |cx, cy| res.get((cy >> sy) * (w >> sx) + (cx >> sx)).copied(),
    );
}

#[inline]
fn dct_dc_residual(quant: i32, setup: &ReconstructBlockSetup, t: InverseTransform2dOuter) -> i32 {
    let mut dc = dequant_coefficient(
        quant,
        setup.params.dc_quant,
        setup.params.dq_denom,
        setup.params.bit_depth,
    );
    if t.log2_width.abs_diff(t.log2_height) % 2 == 1 {
        dc = round2_i32(dc * 2896, 12);
    }
    let in_b = 1i32 << (u32::from(t.bit_depth.bits()) + 7);
    let row =
        round2_i32(dc.clamp(-in_b, in_b - 1) * 64, u32::from(t.row_shift)).clamp(-in_b, in_b - 1);
    let out_b = 1i32 << u32::from(t.bit_depth.bits());
    round2_i32(row * 64, u32::from(t.col_shift)).clamp(-out_b, out_b - 1)
}

#[inline]
pub(super) fn reconstruct_block_setup_with(
    quantizer: &mut QuantizerContext,
    (qindex, plane_id, bit_depth): (u32, PlaneId, BitDepth),
    (lw, lh, tx): (u32, u32, usize),
    (use_tcq, use_ddt, lossless, dpcm): (bool, bool, bool, Option<DpcmDirection>),
) -> ReconstructBlockSetup {
    let (adj_w, adj_h) = (1usize << lw.min(5), 1usize << lh.min(5));
    let (adjusted, samples) = (adj_w * adj_h, (1usize << lw) * (1usize << lh));
    let (dc_quant, ac_quant) = quantizer.quantizers(plane_id, qindex, bit_depth);
    let qm = quantizer.resolve_block_qm(plane_id, tx, adj_w, adj_h, lw, lh);
    ReconstructBlockSetup {
        adjusted,
        samples,
        params: DequantBlockParams {
            dc_quant,
            ac_quant,
            tx_width: adj_w,
            tx_height: adj_h,
            dq_denom: dq_denom(samples, use_tcq, tx),
            bit_depth,
            qm,
        },
        resolve: (tx, lw, lh, use_ddt, lossless, dpcm),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::{dequantize_block_with, inverse_transform_2d_outer_with};

    #[test]
    fn dct_dc_residual_matches_full_transform_for_every_shape_and_bit_depth() {
        let be = crate::test_support::test_backend();
        let mut qctx = QuantizerContext::default();
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            for lw in 2..=6 {
                for lh in 2..=6 {
                    let n = (1usize << lw) * (1usize << lh);
                    let s = reconstruct_block_setup_with(
                        &mut qctx,
                        (220, PlaneId::Y, bd),
                        (lw, lh, DCT_DCT),
                        (true, true, false, None),
                    );
                    assert!(s.params.qm.is_none());
                    let tf = s.transform().unwrap();
                    for qdc in [i32::MIN, -257, -1, 1, 257, i32::MAX] {
                        let (mut q, mut dq, mut res) =
                            (vec![0; s.adjusted], vec![0; s.adjusted], vec![0; n]);
                        q[0] = qdc;
                        dequantize_block_with(be, &s.params, &q, &mut dq).unwrap();
                        inverse_transform_2d_outer_with(be, &tf, &dq, &mut res).unwrap();
                        let dc = dct_dc_residual(qdc, &s, tf);
                        assert!(res.iter().all(|&v| v == dc));
                    }
                }
            }
        }
    }
}
