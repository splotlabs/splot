// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared transform-block reconstruction setup and unified in-place/buffered residual addition.

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};

use splot_core::simd::SimdBackend;
use splot_recon::math::round2_i32;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DequantBlockParams, DpcmDirection,
    FlatDequant, IntraRectBlockSize, InverseTransform2dOuter, InverseTransformAdd, PlaneId,
    ReconSample, SecondaryInverseTransform, TransformClass, coefficient_scan_slice,
    dequant_coefficient, dequantize_with_secondary_and_backend,
    inverse_transform_2d_outer_adjusted_with, inverse_transform_2d_outer_with_scratch_and_backend,
    secondary_inverse_transform_scan_with, tx_class,
};

use super::{
    ADST_ADST, CoeffBlock, D67_PRED, D157_PRED, DCT_DCT, GeneralIntraResidualError, H_PRED,
    IST_4X4_HEIGHT, IST_8X8_HEIGHT, IST_8X8_HEIGHT_RED, LumaTransformTypeContext, SMOOTH_H_PRED,
    block_qm_level, current_quantizers, directional_intra_dir, intra_secondary_transform_kernel,
    invalid_reconstruction_state_error, resolve_block_qm,
};

pub(super) struct ReconstructBlockSetup {
    pub(super) adjusted: usize,
    pub(super) samples: usize,
    pub(super) params: DequantBlockParams,
    resolve: (usize, u32, u32, bool, bool, Option<DpcmDirection>),
}

impl ReconstructBlockSetup {
    pub(super) fn transform(&self) -> splot_recon::Result<InverseTransform2dOuter> {
        let (plane_tx_type, log2_width, log2_height, use_ddt, lossless, dpcm) = self.resolve;
        InverseTransform2dOuter::resolve(
            plane_tx_type,
            log2_width,
            log2_height,
            use_ddt,
            lossless,
            self.params.bit_depth,
            dpcm,
        )
    }

    pub(super) fn fused_pre_dequant(&self) -> Option<InverseTransformAdd> {
        let (plane_tx_type, log2_width, log2_height, use_ddt, lossless, dpcm) = self.resolve;
        if lossless || dpcm.is_some() {
            return None;
        }
        InverseTransformAdd::new(plane_tx_type, log2_width, log2_height, use_ddt)
    }
}

pub fn resolve_secondary_inverse_transform(
    block: CoeffBlock<'_>,
    log2_width: u32,
    log2_height: u32,
    bit_depth: BitDepth,
    luma_context: Option<LumaTransformTypeContext>,
) -> Result<Option<SecondaryInverseTransform>, GeneralIntraResidualError> {
    let Some(ist) = block.intra_ist.filter(|ist| ist.sec_tx_type != 0) else {
        return Ok(None);
    };
    let (tx_width, tx_height) = (
        transform_dimension(log2_width)?,
        transform_dimension(log2_height)?,
    );
    let (w, h) = (tx_width.min(32), tx_height.min(32));
    let n = if w < 8 || h < 8 {
        IST_4X4_HEIGHT
    } else if (tx_width == 8 && tx_height == 8) || block.plane_tx_type() == ADST_ADST {
        IST_8X8_HEIGHT_RED
    } else {
        IST_8X8_HEIGHT
    };
    let (kernel, transpose) = if let Some(luma_context) = luma_context {
        let mps = ist
            .most_probable_stx_set
            .ok_or_else(|| invalid_reconstruction_state_error("active intra IST set"))?;
        let mode = directional_intra_dir(luma_context, (tx_width, tx_height), "intra IST")?;
        (
            intra_secondary_transform_kernel(
                mode,
                block.plane_tx_type(),
                mps.into(),
                tx_width,
                tx_height,
            )?,
            matches!(mode, H_PRED | D157_PRED | D67_PRED | SMOOTH_H_PRED),
        )
    } else {
        if block.plane_tx_type() != DCT_DCT
            || tx_width < 16
            || tx_height < 16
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
    prediction: &[T],
    out: &mut Vec<T>,
    qindex: u32,
    plane_id: PlaneId,
    log2_width: u32,
    log2_height: u32,
    use_tcq: bool,
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
) -> Result<(), GeneralIntraResidualError> {
    crate::test_support::with_auto_backend!(backend => {
        reconstruct_general_intra_coeff_block_rect_with_prediction_into_with(
            backend,
            splot_recon::KernelSelection::default(),
            block,
            prediction,
            out,
            qindex,
            plane_id,
            log2_width,
            log2_height,
            use_tcq,
            luma_context,
            dpcm,
            bit_depth,
            #[cfg(feature = "block-evidence")]
            None,
        )
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_coeff_block_rect_with_prediction_into_with<
    T: ReconSample,
>(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    block: CoeffBlock<'_>,
    prediction: &[T],
    out: &mut Vec<T>,
    qindex: u32,
    plane_id: PlaneId,
    log2_width: u32,
    log2_height: u32,
    use_tcq: bool,
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
    #[cfg(feature = "block-evidence")] capture_origin: Option<(usize, usize)>,
) -> Result<(), GeneralIntraResidualError> {
    let (setup, secondary, quant_plane) = resolve_setup_and_secondary(
        block,
        prediction.len(),
        plane_id,
        (log2_width, log2_height),
        (qindex, use_tcq, false, bit_depth),
        luma_context,
        dpcm,
    )?;
    out.resize(setup.samples, T::default());
    super::with_residual_scratch(|scratch| {
        let residual = intra_residual(
            backend,
            kernels,
            block,
            &setup,
            secondary.as_ref(),
            scratch,
            false,
            #[cfg(feature = "block-evidence")]
            capture_origin.map(|(x, y)| (quant_plane, x, y, qindex)),
        )?;
        #[cfg(feature = "block-evidence")]
        if let Some((x, y)) = capture_origin {
            let size = IntraRectBlockSize::new(log2_width as u8, log2_height as u8)?;
            record_residual(quant_plane, x, y, size, residual, false);
        }
        #[cfg(not(feature = "block-evidence"))]
        let _ = quant_plane;
        splot_recon::reconstruct_add_residual_with(backend, prediction, residual, bit_depth, out)
    })
    .map_err(reconstruct_error)
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_coeff_block_rect_into_frame_with<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    prediction: &[T],
    plane_id: PlaneId,
    x: usize,
    y: usize,
    block_size: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
) -> Result<bool, GeneralIntraResidualError> {
    if bit_depth != workspace.info().bit_depth() {
        return Ok(false);
    }
    let kernels = workspace.kernels();
    let adjusted = block_size.width().min(32) * block_size.height().min(32);
    if block.dense_len() != adjusted {
        return Err(GeneralIntraResidualError::QuantLength {
            expected: adjusted,
            actual: block.dense_len(),
        });
    }
    #[cfg(feature = "block-evidence")]
    let capture = capture_residual(plane_id, x, y, block_size);
    let (quant_plane, effective_dpcm) = effective_plane_dpcm(plane_id, luma_context, dpcm);
    let fused = fused_residual_setup(
        block,
        block_size,
        qindex,
        quant_plane,
        use_tcq && block.use_tcq,
        false,
        effective_dpcm,
        bit_depth,
    );
    let written = workspace.with_rect_block_rows_mut(plane_id, x, y, block_size, |rows| {
        super::with_residual_scratch(|scratch| {
            let (dst, stride) = rows.prediction_target();
            if let Some((fused, flat)) = residual_capture_path!(fused, fused.filter(|_| !capture))
                && fused.add_onto_with(
                    backend,
                    prediction,
                    block.quant,
                    (Some(flat), bit_depth),
                    dst,
                    stride,
                    &mut scratch.transform,
                )
            {
                return Ok(());
            }
            if let Some(luma_context) =
                residual_capture_path!(luma_context, luma_context.filter(|_| !capture))
                && has_secondary(block)
                && add_secondary_fused(
                    (backend, kernels),
                    block,
                    (block_size, PlaneId::Y, bit_depth),
                    (qindex, use_tcq && block.use_tcq, false),
                    Some(luma_context),
                    (Some(prediction), dst, stride),
                    scratch,
                )?
            {
                return Ok(());
            }
            let (setup, secondary, _) = resolve_setup_and_secondary(
                block,
                block_size.sample_count(),
                plane_id,
                (
                    u32::from(block_size.log2_width()),
                    u32::from(block_size.log2_height()),
                ),
                (qindex, use_tcq, false, bit_depth),
                luma_context,
                dpcm,
            )?;
            let residual = intra_residual(
                backend,
                kernels,
                block,
                &setup,
                secondary.as_ref(),
                scratch,
                false,
                #[cfg(feature = "block-evidence")]
                capture.then_some((plane_id, x, y, qindex)),
            )
            .map_err(reconstruct_error)?;
            #[cfg(feature = "block-evidence")]
            if capture {
                record_residual(plane_id, x, y, block_size, residual, false);
            }
            rows.add_block_residual_with(backend, bit_depth, prediction, residual)
                .map_err(reconstruct_error)
        })
    })?;
    Ok(written.is_some())
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub(crate) fn add_general_intra_coeff_block_residual_in_place_with<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    block_size: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
) -> Result<(), GeneralIntraResidualError> {
    super::with_residual_scratch(|scratch| {
        add_coeff_block_residual_in_place_with::<T, false>(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            scratch,
            block,
            (plane_id, x, y, block_size),
            (qindex, use_tcq, false, bit_depth),
            luma_context,
            dpcm,
        )
    })
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub(crate) fn reconstruct_inter_coeff_block_residual_rect_into_with<T: ReconSample>(
    backend: SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    scratch: &mut super::ResidualScratch,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    block_size: IntraRectBlockSize,
    qindex: u32,
    use_tcq: bool,
    use_ddt: bool,
    bit_depth: BitDepth,
) -> Result<(), GeneralIntraResidualError> {
    add_coeff_block_residual_in_place_with::<T, true>(
        backend,
        sink,
        scratch,
        block,
        (plane_id, x, y, block_size),
        (qindex, use_tcq, use_ddt, bit_depth),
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
    scratch: &mut super::ResidualScratch,
    block: CoeffBlock<'_>,
    (plane_id, x, y, block_size): (PlaneId, usize, usize, IntraRectBlockSize),
    (qindex, use_tcq, use_ddt, bit_depth): (u32, bool, bool, BitDepth),
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
) -> Result<(), GeneralIntraResidualError> {
    let kernels = sink.kernels();
    #[cfg(feature = "block-evidence")]
    let capture = capture_residual(plane_id, x, y, block_size);
    let (quant_plane, effective_dpcm) = if IS_INTER {
        (plane_id, None)
    } else {
        effective_plane_dpcm(plane_id, luma_context, dpcm)
    };
    let use_block_tcq = use_tcq && block.use_tcq;
    let fused = fused_residual_setup(
        block,
        block_size,
        qindex,
        quant_plane,
        use_block_tcq,
        use_ddt,
        effective_dpcm,
        bit_depth,
    );
    if let Some((fused, flat)) = residual_capture_path!(fused, fused.filter(|_| !capture)) {
        if IS_INTER && let Some(residual) = fused.flat_residual(block.quant, Some(flat), bit_depth)
        {
            sink.add_constant_residual_rect_block_with(
                backend, plane_id, x, y, block_size, residual,
            )
            .map_err(reconstruct_error)?;
            return Ok(());
        }
        if let Some((dst, stride)) = sink
            .residual_rect_mut(plane_id, x, y, block_size)
            .map_err(reconstruct_error)?
            && fused.add_with(
                backend,
                block.quant,
                (Some(flat), bit_depth),
                dst,
                stride,
                &mut scratch.transform,
            )
        {
            return Ok(());
        }
    }
    let secondary_allowed = IS_INTER || luma_context.is_some();
    if secondary_allowed
        && residual_capture_path!(has_secondary(block), !capture && has_secondary(block))
        && let Some((dst, stride)) = sink
            .residual_rect_mut(plane_id, x, y, block_size)
            .map_err(reconstruct_error)?
        && add_secondary_fused::<T>(
            (backend, kernels),
            block,
            (block_size, quant_plane, bit_depth),
            (qindex, use_block_tcq, use_ddt),
            luma_context,
            (None, dst, stride),
            scratch,
        )?
    {
        return Ok(());
    }
    let (setup, secondary, _) = resolve_setup_and_secondary(
        block,
        block_size.sample_count(),
        plane_id,
        (
            u32::from(block_size.log2_width()),
            u32::from(block_size.log2_height()),
        ),
        (qindex, use_tcq, use_ddt, bit_depth),
        luma_context,
        dpcm,
    )?;
    if IS_INTER
        && residual_capture_path!(true, !capture)
        && block.eob == 1
        && block.plane_tx_type() == DCT_DCT
        && !block.lossless
        && secondary.is_none()
        && setup.params.qm.is_none()
    {
        let transform = setup.transform().map_err(reconstruct_error)?;
        let residual =
            dct_dc_residual(block.quant.first().copied().unwrap_or(0), &setup, transform);
        sink.add_constant_residual_rect_block_with(backend, plane_id, x, y, block_size, residual)
            .map_err(reconstruct_error)?;
        return Ok(());
    }
    let residual = intra_residual(
        backend,
        kernels,
        block,
        &setup,
        secondary.as_ref(),
        scratch,
        true,
        #[cfg(feature = "block-evidence")]
        capture.then_some((plane_id, x, y, qindex)),
    )
    .map_err(reconstruct_error)?;
    #[cfg(feature = "block-evidence")]
    if capture {
        record_residual(plane_id, x, y, block_size, residual, true);
    }
    sink.add_adjusted_residual_rect_block_with(backend, plane_id, x, y, block_size, residual)
        .map_err(reconstruct_error)
}

#[inline]
const fn reconstruct_error(source: splot_recon::ReconError) -> GeneralIntraResidualError {
    GeneralIntraResidualError::Reconstruct { source }
}

#[inline]
const fn effective_plane_dpcm(
    plane_id: PlaneId,
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
) -> (PlaneId, Option<DpcmDirection>) {
    match luma_context {
        Some(ctx) => (PlaneId::Y, ctx.dpcm),
        None => (plane_id, dpcm),
    }
}

#[inline]
fn resolve_setup_and_secondary(
    block: CoeffBlock<'_>,
    prediction_len: usize,
    plane_id: PlaneId,
    (log2_width, log2_height): (u32, u32),
    (qindex, use_tcq, use_ddt, bit_depth): (u32, bool, bool, BitDepth),
    luma_context: Option<LumaTransformTypeContext>,
    dpcm: Option<DpcmDirection>,
) -> Result<
    (
        ReconstructBlockSetup,
        Option<SecondaryInverseTransform>,
        PlaneId,
    ),
    GeneralIntraResidualError,
> {
    let (quant_plane, effective_dpcm) = effective_plane_dpcm(plane_id, luma_context, dpcm);
    let secondary = resolve_secondary_inverse_transform(
        block,
        log2_width,
        log2_height,
        bit_depth,
        luma_context,
    )?;
    let setup = reconstruct_block_setup(
        prediction_len,
        qindex,
        quant_plane,
        log2_width,
        log2_height,
        block.plane_tx_type(),
        use_tcq && block.use_tcq,
        use_ddt,
        block.lossless,
        effective_dpcm,
        bit_depth,
    )?;
    check_dense_len(block, &setup)?;
    Ok((setup, secondary, quant_plane))
}

#[expect(clippy::too_many_arguments)]
#[inline]
fn fused_residual_setup(
    block: CoeffBlock<'_>,
    block_size: IntraRectBlockSize,
    qindex: u32,
    plane_id: PlaneId,
    use_tcq: bool,
    use_ddt: bool,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
) -> Option<(InverseTransformAdd, FlatDequant)> {
    if block.lossless || dpcm.is_some() || has_secondary(block) {
        return None;
    }
    let fused = fused_transform(block, block_size, plane_id, use_ddt)?;
    let (dc_quant, ac_quant) = current_quantizers(plane_id, qindex, bit_depth);
    let dq_denom = dq_denom(block_size.sample_count(), use_tcq, block.plane_tx_type());
    FlatDequant::new(dc_quant, ac_quant, dq_denom).map(|flat| (fused, flat))
}

#[inline]
fn has_secondary(block: CoeffBlock<'_>) -> bool {
    block.intra_ist.is_some_and(|ist| ist.sec_tx_type != 0)
}

#[inline(never)]
fn add_secondary_fused<T: ReconSample>(
    (backend, kernels): (SimdBackend, splot_recon::KernelSelection),
    block: CoeffBlock<'_>,
    (block_size, plane_id, bit_depth): (IntraRectBlockSize, PlaneId, BitDepth),
    (qindex, use_tcq, use_ddt): (u32, bool, bool),
    luma_context: Option<LumaTransformTypeContext>,
    (prediction, dst, stride): (Option<&[T]>, &mut [T], usize),
    scratch: &mut super::ResidualScratch,
) -> Result<bool, GeneralIntraResidualError> {
    if block.lossless || luma_context.is_some_and(|c| c.dpcm.is_some()) {
        return Ok(false);
    }
    let Some(fused) = fused_transform(block, block_size, plane_id, use_ddt) else {
        return Ok(false);
    };
    let Some(secondary) = resolve_secondary_inverse_transform(
        block,
        u32::from(block_size.log2_width()),
        u32::from(block_size.log2_height()),
        bit_depth,
        luma_context,
    )?
    else {
        return Ok(false);
    };
    let (dc_quant, ac_quant) = current_quantizers(plane_id, qindex, bit_depth);
    let samples = block_size.sample_count();
    let dq_denom = dq_denom(samples, use_tcq, block.plane_tx_type());
    if let Some(prediction) = prediction
        && !fused.put_prediction_with(backend, prediction, bit_depth, dst, stride)
    {
        return Ok(false);
    }
    let quant = if block.scan_order {
        splot_recon::SecondaryQuant::Scan(block.quant)
    } else {
        splot_recon::SecondaryQuant::Raster(block.quant)
    };
    fused
        .add_secondary_quant_with(
            backend,
            kernels,
            ((dc_quant, ac_quant, dq_denom), &secondary),
            quant,
            &mut scratch.dequant[..samples],
            (dst, stride),
            &mut scratch.transform,
        )
        .map_err(reconstruct_error)
}

#[inline]
fn fused_transform(
    block: CoeffBlock<'_>,
    block_size: IntraRectBlockSize,
    plane_id: PlaneId,
    use_ddt: bool,
) -> Option<InverseTransformAdd> {
    let plane_tx_type = block.plane_tx_type();
    let fused = InverseTransformAdd::new(
        plane_tx_type,
        block_size.log2_width().into(),
        block_size.log2_height().into(),
        use_ddt,
    )?;
    let (w, h) = (block_size.width(), block_size.height());
    (block.dense_len() == w * h && block_qm_level(plane_id, plane_tx_type, w, h).is_none())
        .then_some(fused)
}

#[inline]
fn dq_denom(pels: usize, use_tcq: bool, plane_tx_type: usize) -> u32 {
    let tcq_two_d = use_tcq && tx_class(plane_tx_type) == TransformClass::TwoD;
    1 << (u32::from(pels > 256) + u32::from(pels > 1024) + u32::from(tcq_two_d))
}

fn raster_quant<'a>(
    block: CoeffBlock<'a>,
    params: &DequantBlockParams,
    scratch: &'a mut [i32],
) -> splot_recon::Result<&'a [i32]> {
    if !block.scan_order {
        return Ok(block.quant);
    }
    let mismatch = splot_recon::ReconError::BufferLengthMismatch {
        expected: 0,
        actual: 0,
    };
    let scan = coefficient_scan_slice(
        params.tx_width,
        params.tx_height,
        tx_class(block.plane_tx_type()),
    )?;
    let scan = scan.get(..block.quant.len()).ok_or(mismatch)?;
    let extent = scan.iter().max().map_or(0, |&pos| usize::from(pos) + 1);
    let raster = scratch.get_mut(..extent).ok_or(mismatch)?;
    raster.fill(0);
    for (&pos, &value) in scan.iter().zip(block.quant) {
        raster[usize::from(pos)] = value;
    }
    Ok(raster)
}

fn dequantize_residual(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    block: CoeffBlock<'_>,
    params: &DequantBlockParams,
    secondary: Option<&SecondaryInverseTransform>,
    raster: &mut [i32],
    out: &mut [i32],
) -> splot_recon::Result<usize> {
    if block.scan_order
        && params.qm.is_none()
        && let Some(secondary) = secondary
        && (params.tx_width, params.tx_height) == (secondary.w, secondary.h)
    {
        return secondary_inverse_transform_scan_with(
            backend,
            kernels,
            &block.quant[..block.quant.len().min(secondary.n)],
            (params.dc_quant, params.ac_quant, params.dq_denom),
            secondary,
            out,
        );
    }
    let quant = raster_quant(block, params, raster)?;
    dequantize_with_secondary_and_backend(backend, kernels, params, quant, secondary, out)
}

#[cfg_attr(
    feature = "block-evidence",
    expect(clippy::too_many_arguments, reason = "optional native sample location")
)]
fn intra_residual<'s>(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    block: CoeffBlock<'_>,
    setup: &ReconstructBlockSetup,
    secondary: Option<&SecondaryInverseTransform>,
    scratch: &'s mut super::ResidualScratch,
    adjusted: bool,
    #[cfg(feature = "block-evidence")] capture: Option<(PlaneId, usize, usize, u32)>,
) -> splot_recon::Result<&'s [i32]> {
    let dequant = &mut scratch.dequant[..setup.adjusted];
    let coded = dequantize_residual(
        backend,
        kernels,
        block,
        &setup.params,
        secondary,
        &mut scratch.dequant_pair,
        dequant,
    )?;
    let transform = setup.transform()?;
    #[cfg(feature = "block-evidence")]
    if let Some((PlaneId::Y, x, y, qindex)) = capture
        && secondary.is_none()
        && !block.scan_order
        && setup.params.qm.is_none()
        && setup.adjusted == setup.samples
        && let Ok(area) =
            splot_recon::PlaneRect::new(x, y, setup.params.tx_width, setup.params.tx_height)
    {
        let residual = &mut scratch.residual[..setup.samples];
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
                &mut scratch.dequant_pair,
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
                    (dequant, &scratch.dequant_pair, result),
                );
                observed = true;
            }
        });
        if observed {
            return Ok(&scratch.residual[..setup.samples]);
        }
    }
    if adjusted {
        let residual = &mut scratch.residual[..setup.adjusted];
        inverse_transform_2d_outer_adjusted_with(
            backend,
            &transform,
            &dequant[..coded],
            residual,
            &mut scratch.dequant_pair,
        )?;
        Ok(residual)
    } else {
        let residual = &mut scratch.residual[..setup.samples];
        inverse_transform_2d_outer_with_scratch_and_backend(
            backend,
            &transform,
            &dequant[..coded],
            residual,
            &mut scratch.dequant_pair,
        )?;
        Ok(residual)
    }
}

#[cfg(feature = "block-evidence")]
#[inline]
pub(super) fn capture_residual(
    plane: PlaneId,
    x: usize,
    y: usize,
    size: IntraRectBlockSize,
) -> bool {
    stages::captures_block(plane, stages::block_rect(x, y, size))
}

#[cfg(feature = "block-evidence")]
pub(super) fn record_residual(
    plane: PlaneId,
    x: usize,
    y: usize,
    size: IntraRectBlockSize,
    residual: &[i32],
    adjusted: bool,
) {
    let width = size.width();
    let shift_x = usize::from(adjusted && width == 64);
    let shift_y = usize::from(adjusted && size.height() == 64);
    stages::transform_samples(
        DecodeStage::Residual,
        plane,
        stages::block_rect(x, y, size),
        true,
        |x, y| {
            residual
                .get((y >> shift_y) * (width >> shift_x) + (x >> shift_x))
                .copied()
        },
    );
}

pub(super) fn check_dense_len(
    block: CoeffBlock<'_>,
    setup: &ReconstructBlockSetup,
) -> Result<(), GeneralIntraResidualError> {
    if block.dense_len() != setup.adjusted {
        return Err(GeneralIntraResidualError::QuantLength {
            expected: setup.adjusted,
            actual: block.dense_len(),
        });
    }
    Ok(())
}

#[inline]
fn dct_dc_residual(
    quant: i32,
    setup: &ReconstructBlockSetup,
    transform: InverseTransform2dOuter,
) -> i32 {
    let mut dc = dequant_coefficient(
        quant,
        setup.params.dc_quant,
        setup.params.dq_denom,
        setup.params.bit_depth,
    );
    if transform.log2_width.abs_diff(transform.log2_height) % 2 == 1 {
        dc = round2_i32(dc * 2896, 12);
    }
    let input_bound = 1i32 << (u32::from(transform.bit_depth.bits()) + 7);
    let row = round2_i32(
        dc.clamp(-input_bound, input_bound - 1) * 64,
        u32::from(transform.row_shift),
    )
    .clamp(-input_bound, input_bound - 1);
    let output_bound = 1i32 << u32::from(transform.bit_depth.bits());
    round2_i32(row * 64, u32::from(transform.col_shift)).clamp(-output_bound, output_bound - 1)
}

fn transform_dimension(log2_dim: u32) -> Result<usize, GeneralIntraResidualError> {
    if !(2..=6).contains(&log2_dim) {
        return Err(invalid_reconstruction_state_error(
            "intra IST transform shape",
        ));
    }
    Ok(1usize << log2_dim)
}

#[expect(clippy::too_many_arguments)]
#[inline]
pub(super) fn reconstruct_block_setup(
    prediction_len: usize,
    qindex: u32,
    plane_id: PlaneId,
    log2_width: u32,
    log2_height: u32,
    plane_tx_type: usize,
    use_tcq: bool,
    use_ddt: bool,
    lossless: bool,
    dpcm: Option<DpcmDirection>,
    bit_depth: BitDepth,
) -> Result<ReconstructBlockSetup, GeneralIntraResidualError> {
    let (orig_w, orig_h) = (1usize << log2_width, 1usize << log2_height);
    let (adj_w, adj_h) = (1usize << log2_width.min(5), 1usize << log2_height.min(5));
    let (adjusted, samples) = (adj_w * adj_h, orig_w * orig_h);
    if prediction_len != samples {
        return Err(GeneralIntraResidualError::PredictionLength {
            expected: samples,
            actual: prediction_len,
        });
    }
    let dq_denom = dq_denom(samples, use_tcq, plane_tx_type);
    let (dc_quant, ac_quant) = current_quantizers(plane_id, qindex, bit_depth);
    let qm = resolve_block_qm(
        plane_id,
        plane_tx_type,
        adj_w,
        adj_h,
        log2_width,
        log2_height,
    );
    Ok(ReconstructBlockSetup {
        adjusted,
        samples,
        params: DequantBlockParams {
            dc_quant,
            ac_quant,
            tx_width: adj_w,
            tx_height: adj_h,
            dq_denom,
            bit_depth,
            qm,
        },
        resolve: (
            plane_tx_type,
            log2_width,
            log2_height,
            use_ddt,
            lossless,
            dpcm,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::{dequantize_block_with, inverse_transform_2d_outer_with};

    #[test]
    fn dct_dc_residual_matches_full_transform_for_every_shape_and_bit_depth() {
        let backend = crate::test_support::test_backend();
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            for log2_width in 2..=6 {
                for log2_height in 2..=6 {
                    let samples = (1usize << log2_width) * (1usize << log2_height);
                    let setup = reconstruct_block_setup(
                        samples,
                        220,
                        PlaneId::Y,
                        log2_width,
                        log2_height,
                        DCT_DCT,
                        true,
                        true,
                        false,
                        None,
                        bit_depth,
                    )
                    .unwrap();
                    assert!(setup.params.qm.is_none());
                    for quant_dc in [i32::MIN, -257, -1, 1, 257, i32::MAX] {
                        let mut quant = vec![0; setup.adjusted];
                        quant[0] = quant_dc;
                        let (mut dequant, mut residual) =
                            (vec![0; setup.adjusted], vec![0; setup.samples]);
                        dequantize_block_with(backend, &setup.params, &quant, &mut dequant)
                            .unwrap();
                        inverse_transform_2d_outer_with(
                            backend,
                            &setup.transform().unwrap(),
                            &dequant,
                            &mut residual,
                        )
                        .unwrap();
                        let dc = dct_dc_residual(quant_dc, &setup, setup.transform().unwrap());
                        assert!(residual.iter().all(|&v| v == dc));
                    }
                }
            }
        }
    }
}
