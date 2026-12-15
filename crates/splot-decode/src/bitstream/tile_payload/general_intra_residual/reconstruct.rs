// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared transform-block reconstruction setup and unified in-place/buffered residual addition.

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};
use splot_core::simd::SimdBackend;
use splot_recon::math::round2_i32;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DequantBlockParams, DpcmDirection,
    FlatDequant, IntraRectBlockSize, InverseTransform2dOuter, InverseTransformAdd, KernelSelection,
    PlaneId, ReconError, ReconSample, SecondaryInverseTransform, SecondaryQuant, TransformClass,
    coefficient_scan_slice, dequant_coefficient, dequantize_with_secondary_and_backend,
    inverse_transform_2d_outer_adjusted_with, inverse_transform_2d_outer_with_scratch_and_backend,
    secondary_inverse_transform_scan_with, tx_class,
};

use super::{
    ADST_ADST, CoeffBlock, D67_PRED, D157_PRED, DCT_DCT, GeneralIntraResidualError as E, H_PRED,
    IST_4X4_HEIGHT, IST_8X8_HEIGHT, IST_8X8_HEIGHT_RED, LumaTransformTypeContext, ResidualScratch,
    SMOOTH_H_PRED, current_quantizers, directional_intra_dir, intra_secondary_transform_kernel,
    invalid_reconstruction_state_error, resolve_block_qm,
};

type Res<T> = Result<T, E>;

pub_structs! {
    pub(super) struct ReconstructBlockSetup {
        pub(super) adjusted: usize, pub(super) samples: usize, pub(super) params: DequantBlockParams,
        resolve: (usize, u32, u32, bool, bool, Option<DpcmDirection>),
    }
}
impl ReconstructBlockSetup {
    crate_getters! {
        pub(super) fn transform(&self) -> splot_recon::Result<InverseTransform2dOuter> {
            let (tx, lw, lh, ddt, ll, dpcm) = self.resolve;
            InverseTransform2dOuter::resolve(tx, lw, lh, ddt, ll, self.params.bit_depth, dpcm)
        }
        pub(super) fn fused_pre_dequant(&self) -> Option<InverseTransformAdd> {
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
    let Some(ist) = block.intra_ist.filter(|i| i.sec_tx_type != 0) else {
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

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_coeff_block_rect_with_prediction_into<T: ReconSample>(
    block: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    qindex: u32,
    plane_id: PlaneId,
    lw: u32,
    lh: u32,
    use_tcq: bool,
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bd: BitDepth,
) -> Res<()> {
    let mut sc = super::ResidualScratch::boxed();
    crate::test_support::with_auto_backend!(b => {
        reconstruct_general_intra_coeff_block_rect_with_prediction_into_with(
            b, KernelSelection::default(), &mut sc, block, pred, out, qindex, plane_id, lw, lh, use_tcq, luma_ctx, dpcm, bd,
            #[cfg(feature = "block-evidence")] None,
        )
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_coeff_block_rect_with_prediction_into_with<
    T: ReconSample,
>(
    backend: SimdBackend,
    kernels: KernelSelection,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    pred: &[T],
    out: &mut Vec<T>,
    qindex: u32,
    plane_id: PlaneId,
    lw: u32,
    lh: u32,
    use_tcq: bool,
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
    #[cfg(feature = "block-evidence")] capture_origin: Option<(usize, usize)>,
) -> Res<()> {
    let (setup, sec, quant_plane) = resolve_setup_and_secondary(
        sc,
        block,
        pred.len(),
        plane_id,
        (lw, lh),
        (qindex, use_tcq, false, bit_depth),
        luma_ctx,
        dpcm,
    )?;
    out.resize(setup.samples, T::default());
    let res = intra_residual(
        backend,
        kernels,
        block,
        &setup,
        sec.as_ref(),
        sc,
        false,
        #[cfg(feature = "block-evidence")]
        capture_origin.map(|(x, y)| (quant_plane, x, y, qindex)),
    )?;
    #[cfg(feature = "block-evidence")]
    if let Some((x, y)) = capture_origin {
        record_residual(
            quant_plane,
            x,
            y,
            IntraRectBlockSize::new(lw as u8, lh as u8)?,
            res,
            false,
        );
    }
    #[cfg(not(feature = "block-evidence"))]
    let _ = quant_plane;
    splot_recon::reconstruct_add_residual_with(backend, pred, res, bit_depth, out)
        .map_err(Into::into)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_coeff_block_rect_into_frame_with<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    pred: &[T],
    plane_id: PlaneId,
    x: usize,
    y: usize,
    bs: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bd: BitDepth,
) -> Res<bool> {
    if bd != workspace.info().bit_depth() {
        return Ok(false);
    }
    let (kernels, adjusted) = (
        workspace.kernels(),
        bs.width().min(32) * bs.height().min(32),
    );
    if block.dense_len() != adjusted {
        return Err(E::QuantLength {
            expected: adjusted,
            actual: block.dense_len(),
        });
    }
    #[cfg(feature = "block-evidence")]
    let capture = capture_residual(plane_id, x, y, bs);
    let (qplane, eff_dpcm) = effective_plane_dpcm(plane_id, luma_ctx, dpcm);
    let fused = fused_residual_setup(
        sc,
        block,
        bs,
        (
            qindex,
            qplane,
            use_tcq && block.use_tcq,
            false,
            eff_dpcm,
            bd,
        ),
    );
    let written = workspace.with_rect_block_rows_mut(plane_id, x, y, bs, |rows| -> Res<()> {
        let (dst, stride) = rows.prediction_target();
        if let Some((f, flat)) = residual_capture_path!(fused, fused.filter(|_| !capture))
            && f.add_onto_with(
                backend,
                pred,
                block.quant,
                (Some(flat), bd),
                dst,
                stride,
                &mut sc.transform,
            )
        {
            return Ok(());
        }
        if let Some(ctx) = residual_capture_path!(luma_ctx, luma_ctx.filter(|_| !capture))
            && has_secondary(block)
            && add_secondary_fused(
                (backend, kernels),
                block,
                (bs, PlaneId::Y, bd),
                (qindex, use_tcq && block.use_tcq, false),
                Some(ctx),
                (Some(pred), dst, stride),
                sc,
            )?
        {
            return Ok(());
        }
        let (setup, sec, _) = resolve_setup_and_secondary(
            sc,
            block,
            bs.sample_count(),
            plane_id,
            (bs.log2_width().into(), bs.log2_height().into()),
            (qindex, use_tcq, false, bd),
            luma_ctx,
            dpcm,
        )?;
        let res = intra_residual(
            backend,
            kernels,
            block,
            &setup,
            sec.as_ref(),
            sc,
            false,
            #[cfg(feature = "block-evidence")]
            capture.then_some((plane_id, x, y, qindex)),
        )?;
        #[cfg(feature = "block-evidence")]
        if capture {
            record_residual(plane_id, x, y, bs, res, false);
        }
        Ok(rows.add_block_residual_with(backend, bd, pred, res)?)
    })?;
    Ok(written.is_some())
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub(crate) fn add_general_intra_coeff_block_residual_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    bs: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bd: BitDepth,
) -> Res<()> {
    add_coeff_block_residual_in_place_with::<T, false>(
        backend,
        &mut CurrentFrameSurface::Frame(workspace),
        sc,
        block,
        (plane_id, x, y, bs),
        (qindex, use_tcq, false, bd),
        luma_ctx,
        dpcm,
    )
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub(crate) fn reconstruct_inter_coeff_block_residual_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    bs: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    use_ddt: bool,
    bd: BitDepth,
) -> Res<()> {
    add_coeff_block_residual_in_place_with::<T, true>(
        backend,
        sink,
        sc,
        block,
        (plane_id, x, y, bs),
        (qindex, use_tcq, use_ddt, bd),
        None,
        None,
    )
}

#[expect(clippy::too_many_arguments)]
#[expect(
    clippy::inline_always,
    reason = "specializes inter vs intra hot residual path"
)]
#[inline(always)]
fn add_coeff_block_residual_in_place_with<T: ReconSample, const IS_INTER: bool>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    (plane_id, x, y, bs): (PlaneId, usize, usize, IntraRectBlockSize),
    (qindex, use_tcq, use_ddt, bd): (u32, bool, bool, BitDepth),
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
) -> Res<()> {
    let kernels = sink.kernels();
    #[cfg(feature = "block-evidence")]
    let capture = capture_residual(plane_id, x, y, bs);
    let (qplane, eff_dpcm) = if IS_INTER {
        (plane_id, None)
    } else {
        effective_plane_dpcm(plane_id, luma_ctx, dpcm)
    };
    let block_tcq = use_tcq && block.use_tcq;
    let fused = fused_residual_setup(
        sc,
        block,
        bs,
        (qindex, qplane, block_tcq, use_ddt, eff_dpcm, bd),
    );
    if let Some((f, flat)) = residual_capture_path!(fused, fused.filter(|_| !capture)) {
        if IS_INTER && let Some(res) = f.flat_residual(block.quant, Some(flat), bd) {
            return Ok(
                sink.add_constant_residual_rect_block_with(backend, plane_id, x, y, bs, res)?
            );
        }
        if let Some((dst, stride)) = sink.residual_rect_mut(plane_id, x, y, bs)?
            && f.add_with(
                backend,
                block.quant,
                (Some(flat), bd),
                dst,
                stride,
                &mut sc.transform,
            )
        {
            return Ok(());
        }
    }
    if (IS_INTER || luma_ctx.is_some())
        && residual_capture_path!(has_secondary(block), !capture && has_secondary(block))
        && let Some((dst, stride)) = sink.residual_rect_mut(plane_id, x, y, bs)?
        && add_secondary_fused::<T>(
            (backend, kernels),
            block,
            (bs, qplane, bd),
            (qindex, block_tcq, use_ddt),
            luma_ctx,
            (None, dst, stride),
            sc,
        )?
    {
        return Ok(());
    }
    let (setup, sec, _) = resolve_setup_and_secondary(
        sc,
        block,
        bs.sample_count(),
        plane_id,
        (bs.log2_width().into(), bs.log2_height().into()),
        (qindex, use_tcq, use_ddt, bd),
        luma_ctx,
        dpcm,
    )?;
    if IS_INTER
        && residual_capture_path!(true, !capture)
        && block.eob == 1
        && block.plane_tx_type() == DCT_DCT
        && !block.lossless
        && sec.is_none()
        && setup.params.qm.is_none()
    {
        let res = dct_dc_residual(
            block.quant.first().copied().unwrap_or(0),
            &setup,
            setup.transform()?,
        );
        return Ok(sink.add_constant_residual_rect_block_with(backend, plane_id, x, y, bs, res)?);
    }
    let res = intra_residual(
        backend,
        kernels,
        block,
        &setup,
        sec.as_ref(),
        sc,
        true,
        #[cfg(feature = "block-evidence")]
        capture.then_some((plane_id, x, y, qindex)),
    )?;
    #[cfg(feature = "block-evidence")]
    if capture {
        record_residual(plane_id, x, y, bs, res, true);
    }
    Ok(sink.add_adjusted_residual_rect_block_with(backend, plane_id, x, y, bs, res)?)
}

crate_getters! {
    const fn effective_plane_dpcm(plane_id: PlaneId, luma_ctx: Option<LumaTransformTypeContext>, dpcm: Option<DpcmDirection>) -> (PlaneId, Option<DpcmDirection>) => match luma_ctx { Some(ctx) => (PlaneId::Y, ctx.dpcm), None => (plane_id, dpcm) };
    fn has_secondary(block: CoeffBlock<'_>) -> bool => block.intra_ist.is_some_and(|ist| ist.sec_tx_type != 0);
    fn dq_denom(pels: usize, use_tcq: bool, tx: usize) -> u32 => 1 << (u32::from(pels > 256) + u32::from(pels > 1024) + u32::from(use_tcq && tx_class(tx) == TransformClass::TwoD));
    #[cfg(feature = "block-evidence")]
    pub(super) fn capture_residual(plane: PlaneId, x: usize, y: usize, size: IntraRectBlockSize) -> bool => stages::captures_block(plane, stages::block_rect(x, y, size));
    pub(super) fn check_dense_len(block: CoeffBlock<'_>, setup: &ReconstructBlockSetup) -> Res<()> => if block.dense_len() != setup.adjusted { Err(E::QuantLength { expected: setup.adjusted, actual: block.dense_len() }) } else { Ok(()) };
}

#[expect(clippy::too_many_arguments)]
#[inline]
fn resolve_setup_and_secondary(
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    pred_len: usize,
    plane_id: PlaneId,
    (lw, lh): (u32, u32),
    (qindex, use_tcq, use_ddt, bd): (u32, bool, bool, BitDepth),
    luma_ctx: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
) -> Res<(
    ReconstructBlockSetup,
    Option<SecondaryInverseTransform>,
    PlaneId,
)> {
    let (qplane, eff_dpcm) = effective_plane_dpcm(plane_id, luma_ctx, dpcm);
    let sec = resolve_secondary_inverse_transform(block, lw, lh, bd, luma_ctx)?;
    let setup = reconstruct_block_setup(
        Some(sc),
        (pred_len, qindex, qplane, bd),
        (lw, lh, block.plane_tx_type()),
        (use_tcq && block.use_tcq, use_ddt, block.lossless, eff_dpcm),
    )?;
    check_dense_len(block, &setup)?;
    Ok((setup, sec, qplane))
}

#[inline]
fn fused_residual_setup(
    sc: &mut ResidualScratch,
    block: CoeffBlock<'_>,
    bs: IntraRectBlockSize,
    (qindex, plane_id, use_tcq, use_ddt, dpcm, bd): (
        u32,
        PlaneId,
        bool,
        bool,
        Option<DpcmDirection>,
        BitDepth,
    ),
) -> Option<(InverseTransformAdd, FlatDequant)> {
    if block.lossless || dpcm.is_some() || has_secondary(block) {
        return None;
    }
    let fused = fused_transform(sc, block, bs, plane_id, use_ddt)?;
    let (dc_q, ac_q) = sc.quantizers(plane_id, qindex, bd);
    FlatDequant::new(
        dc_q,
        ac_q,
        dq_denom(bs.sample_count(), use_tcq, block.plane_tx_type()),
    )
    .map(|flat| (fused, flat))
}

#[inline(never)]
fn add_secondary_fused<T: ReconSample>(
    (backend, kernels): (SimdBackend, KernelSelection),
    block: CoeffBlock<'_>,
    (bs, plane_id, bd): (IntraRectBlockSize, PlaneId, BitDepth),
    (qindex, use_tcq, use_ddt): (u32, bool, bool),
    luma_ctx: Option<LumaTransformTypeContext>,
    (pred, dst, stride): (Option<&[T]>, &mut [T], usize),
    sc: &mut ResidualScratch,
) -> Res<bool> {
    if block.lossless || luma_ctx.is_some_and(|c| c.dpcm.is_some()) {
        return Ok(false);
    }
    let Some(fused) = fused_transform(sc, block, bs, plane_id, use_ddt) else {
        return Ok(false);
    };
    let Some(sec) = resolve_secondary_inverse_transform(
        block,
        bs.log2_width().into(),
        bs.log2_height().into(),
        bd,
        luma_ctx,
    )?
    else {
        return Ok(false);
    };
    let ((dc_q, ac_q), samples) = (sc.quantizers(plane_id, qindex, bd), bs.sample_count());
    let denom = dq_denom(samples, use_tcq, block.plane_tx_type());
    if let Some(p) = pred
        && !fused.put_prediction_with(backend, p, bd, dst, stride)
    {
        return Ok(false);
    }
    let quant = if block.scan_order {
        SecondaryQuant::Scan(block.quant)
    } else {
        SecondaryQuant::Raster(block.quant)
    };
    Ok(fused.add_secondary_quant_with(
        backend,
        kernels,
        ((dc_q, ac_q, denom), &sec),
        quant,
        &mut sc.dequant[..samples],
        (dst, stride),
        &mut sc.transform,
    )?)
}

#[inline]
fn fused_transform(
    sc: &ResidualScratch,
    block: CoeffBlock<'_>,
    bs: IntraRectBlockSize,
    plane_id: PlaneId,
    use_ddt: bool,
) -> Option<InverseTransformAdd> {
    let tx = block.plane_tx_type();
    let fused =
        InverseTransformAdd::new(tx, bs.log2_width().into(), bs.log2_height().into(), use_ddt)?;
    let (w, h) = (bs.width(), bs.height());
    (block.dense_len() == w * h && sc.block_qm_level(plane_id, tx, w, h).is_none()).then_some(fused)
}

fn raster_quant<'a>(
    block: CoeffBlock<'a>,
    params: &DequantBlockParams,
    scratch: &'a mut [i32],
) -> splot_recon::Result<&'a [i32]> {
    if !block.scan_order {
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

#[cfg_attr(
    feature = "block-evidence",
    expect(clippy::too_many_arguments, reason = "optional native sample location")
)]
fn intra_residual<'s>(
    backend: SimdBackend,
    kernels: KernelSelection,
    block: CoeffBlock<'_>,
    setup: &ReconstructBlockSetup,
    sec: Option<&SecondaryInverseTransform>,
    sc: &'s mut ResidualScratch,
    adjusted: bool,
    #[cfg(feature = "block-evidence")] capture: Option<(PlaneId, usize, usize, u32)>,
) -> splot_recon::Result<&'s [i32]> {
    let (dequant, p) = (&mut sc.dequant[..setup.adjusted], &setup.params);
    let coded = if block.scan_order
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
        && !block.scan_order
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
    let res = &mut sc.residual[..if adjusted {
        setup.adjusted
    } else {
        setup.samples
    }];
    if adjusted {
        inverse_transform_2d_outer_adjusted_with(
            backend,
            &transform,
            &dequant[..coded],
            res,
            &mut sc.dequant_pair,
        )?;
    } else {
        inverse_transform_2d_outer_with_scratch_and_backend(
            backend,
            &transform,
            &dequant[..coded],
            res,
            &mut sc.dequant_pair,
        )?;
    }
    Ok(res)
}

#[cfg(feature = "block-evidence")]
pub(super) fn record_residual(
    plane: PlaneId,
    x: usize,
    y: usize,
    size: IntraRectBlockSize,
    res: &[i32],
    adjusted: bool,
) {
    let (w, sx, sy) = (
        size.width(),
        usize::from(adjusted && size.width() == 64),
        usize::from(adjusted && size.height() == 64),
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
pub(super) fn reconstruct_block_setup(
    sc: Option<&mut ResidualScratch>,
    (pred_len, qindex, plane_id, bit_depth): (usize, u32, PlaneId, BitDepth),
    (lw, lh, tx): (u32, u32, usize),
    (use_tcq, use_ddt, lossless, dpcm): (bool, bool, bool, Option<DpcmDirection>),
) -> Res<ReconstructBlockSetup> {
    let (adj_w, adj_h) = (1usize << lw.min(5), 1usize << lh.min(5));
    let (adjusted, samples) = (adj_w * adj_h, (1usize << lw) * (1usize << lh));
    if pred_len != samples {
        return Err(E::PredictionLength {
            expected: samples,
            actual: pred_len,
        });
    }
    let ((dc_quant, ac_quant), qm) = match sc {
        Some(sc) => (
            sc.quantizers(plane_id, qindex, bit_depth),
            sc.resolve_block_qm(plane_id, tx, adj_w, adj_h, lw, lh),
        ),
        None => (
            current_quantizers(plane_id, qindex, bit_depth),
            resolve_block_qm(plane_id, tx, adj_w, adj_h, lw, lh),
        ),
    };
    Ok(ReconstructBlockSetup {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::{dequantize_block_with, inverse_transform_2d_outer_with};

    #[test]
    fn dct_dc_residual_matches_full_transform_for_every_shape_and_bit_depth() {
        let be = crate::test_support::test_backend();
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            for lw in 2..=6 {
                for lh in 2..=6 {
                    let n = (1usize << lw) * (1usize << lh);
                    let s = reconstruct_block_setup(
                        None,
                        (n, 220, PlaneId::Y, bd),
                        (lw, lh, DCT_DCT),
                        (true, true, false, None),
                    )
                    .unwrap();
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
