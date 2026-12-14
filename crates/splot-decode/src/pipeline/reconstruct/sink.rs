// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block reconstruction sinks: DC, palette, and inter-residual entries plus the shared write tail.

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DpcmDirection, IntraDcEdges, IntraPredictionScratchBuffer,
    IntraRectBlockSize, PlaneId, ReconSample, predict_intra_dc_rect_value,
    predict_intra_ibp_dc_rect_into_with,
};
#[cfg(test)]
use splot_recon::{
    CurrentFrameSurface, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneRect, PlaneSize,
};

#[cfg(test)]
use crate::Result;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaPalette, LumaTransformTypeContext,
    add_general_intra_coeff_block_residual_in_place_with,
    reconstruct_general_intra_coeff_block_rect_into_frame_with,
    reconstruct_general_intra_coeff_block_rect_with_prediction_into_with,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IntraEdgeAvailability {
    pub(crate) above: bool,
    pub(crate) left: bool,
}

impl IntraEdgeAvailability {
    pub(crate) const fn new(above: bool, left: bool) -> Self {
        Self { above, left }
    }

    pub(crate) const fn read_edge_available(self, above: bool) -> bool {
        if above { self.above } else { self.left }
    }

    pub(crate) const fn available_sample_limits(self) -> (Option<usize>, Option<usize>) {
        (
            if self.left { None } else { Some(0) },
            if self.above { None } else { Some(0) },
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct IntraTarget {
    pub(crate) plane_id: PlaneId,
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) size: IntraRectBlockSize,
    pub(crate) qindex: u32,
    pub(crate) use_tcq: bool,
    pub(crate) luma_context: Option<LumaTransformTypeContext>,
    pub(crate) dpcm: Option<DpcmDirection>,
    pub(crate) bit_depth: BitDepth,
}

impl IntraTarget {
    pub(crate) fn from_log2(
        plane_id: PlaneId,
        (x, y): (usize, usize),
        (log2_width, log2_height): (u32, u32),
        qindex: u32,
        bit_depth: BitDepth,
    ) -> core::result::Result<Self, GeneralIntraResidualError> {
        let size = IntraRectBlockSize::new(
            u8::try_from(log2_width).unwrap_or(u8::MAX),
            u8::try_from(log2_height).unwrap_or(u8::MAX),
        )?;
        Ok(Self {
            plane_id,
            x,
            y,
            size,
            qindex,
            use_tcq: false,
            luma_context: None,
            dpcm: None,
            bit_depth,
        })
    }

    pub(crate) const fn with_luma(
        mut self,
        use_tcq: bool,
        luma_context: Option<LumaTransformTypeContext>,
    ) -> Self {
        self.use_tcq = use_tcq;
        self.luma_context = luma_context;
        self
    }

    pub(crate) const fn with_dpcm(mut self, dpcm: Option<DpcmDirection>) -> Self {
        self.dpcm = dpcm;
        self
    }
}

#[cfg(test)]
pub(crate) fn new_general_intra_workspace<T: ReconSample>(
    luma_width: usize,
    luma_height: usize,
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
) -> Result<CurrentFrameWorkspace<T>> {
    let luma_rect = PlaneRect::new(0, 0, luma_width, luma_height)?;
    let luma_size = PlaneSize::new(luma_width, luma_height)?;
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        pixel_format,
        luma_size,
        luma_rect,
    )?;
    Ok(CurrentFrameWorkspace::<T>::new(info, T::default())?)
}

pub(crate) fn add_residual_if_nonzero<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
) -> core::result::Result<(), GeneralIntraResidualError> {
    if block.eob != 0 {
        add_general_intra_coeff_block_residual_in_place_with(
            backend,
            workspace,
            block,
            t.plane_id,
            t.x,
            t.y,
            t.size,
            t.qindex,
            t.use_tcq,
            t.luma_context,
            t.dpcm,
            t.bit_depth,
        )?;
    }
    Ok(())
}

#[cfg(feature = "block-evidence")]
#[inline]
fn observe_dc<T: ReconSample>(
    frame: &splot_recon::IntraBlockFrame<'_, T>,
    t: IntraTarget,
    availability: IntraEdgeAvailability,
) {
    use crate::block_evidence::{PredictionOperand, PredictionOperation};
    stages::prediction(|selection| {
        let Some(block) = stages::block_rect(t.x, t.y, t.size) else {
            return;
        };
        if selection.plane != t.plane_id || !selection.inside(block) {
            return;
        }
        match (availability.left, availability.above) {
            (true, false) if t.x > 0 => {
                let mut column = [T::default(); 64];
                let Some(edge) = column.get_mut(..block.height()) else {
                    return;
                };
                if frame.left_column(edge) == edge.len() {
                    selection.record(
                        block,
                        PredictionOperation::DcLeft {
                            shift: t.size.log2_height(),
                        },
                        edge.iter().enumerate().map(|(i, v)| PredictionOperand {
                            x: t.x - 1,
                            y: t.y + i,
                            value: v.to_u16(),
                        }),
                    );
                }
            }
            (false, true) if t.y > 0 => {
                if let Some(edge) = frame.above_row().get(..block.width()) {
                    selection.record(
                        block,
                        PredictionOperation::DcAbove {
                            shift: t.size.log2_width(),
                        },
                        edge.iter().enumerate().map(|(i, v)| PredictionOperand {
                            x: t.x + i,
                            y: t.y - 1,
                            value: v.to_u16(),
                        }),
                    );
                }
            }
            _ => {}
        }
    });
}

pub(crate) fn reconstruct_dc_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    ibp_dc: bool,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let in_frame = workspace.with_intra_block_frame(t.plane_id, t.x, t.y, t.size, |frame| {
        #[cfg(feature = "block-evidence")]
        if !ibp_dc {
            observe_dc(frame, t, availability);
        }
        frame.predict_dc_with(
            backend,
            t.size,
            t.bit_depth,
            [availability.left, availability.above],
            ibp_dc,
        )
    })?;
    if in_frame.is_some() {
        #[cfg(feature = "block-evidence")]
        if let Some(rect) = stages::block_rect(t.x, t.y, t.size) {
            stages::surface_prediction(
                &splot_recon::CurrentFrameSurface::Frame(workspace),
                t.plane_id,
                rect,
            );
            if block.eob == 0 {
                stages::skip_residual(t.plane_id, Some(rect));
            }
        }
        return add_residual_if_nonzero(backend, workspace, block, t);
    }
    let mut edges = splot_recon::CurrentFrameIntraEdges::default();
    workspace.intra_dc_edges_for_rect_into(t.plane_id, t.x, t.y, t.size, &mut edges)?;
    let dc_edges = IntraDcEdges::new(
        availability.left.then(|| edges.left_samples()).flatten(),
        availability.above.then(|| edges.above_samples()).flatten(),
    );
    let width = t.size.width();
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        if ibp_dc {
            predict_intra_ibp_dc_rect_into_with(
                backend,
                t.bit_depth,
                t.size,
                dc_edges,
                output,
                stride,
            )?;
        } else {
            let dc = predict_intra_dc_rect_value(t.bit_depth, t.size, dc_edges)?;
            for row in output.chunks_mut(stride) {
                let filled = width.min(row.len());
                row[..filled].fill(dc);
            }
        }
        Ok(())
    })
}

pub(crate) fn reconstruct_luma_palette_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    palette: LumaPalette,
    color_map: &[u8],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let expected = t.size.sample_count();
    if color_map.len() != expected {
        return Err(GeneralIntraResidualError::PredictionLength {
            expected,
            actual: color_map.len(),
        });
    }
    let mut prediction = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Primary,
        PlaneId::Y,
        expected,
    )?;
    let fill_result = splot_recon::predict_intra_palette_into_with(
        backend,
        workspace.kernels(),
        &palette.colors(),
        color_map,
        &mut prediction,
    )
    .map_err(GeneralIntraResidualError::from)
    .and_then(|max_index| {
        if usize::from(max_index) < palette.size() {
            Ok(())
        } else {
            Err(GeneralIntraResidualError::PaletteColorIndex {
                color_index: usize::from(max_index),
                palette_size: palette.size(),
            })
        }
    });
    if let Err(error) = fill_result {
        workspace
            .recycle_intra_prediction_buffer(IntraPredictionScratchBuffer::Primary, prediction);
        return Err(error);
    }
    write_intra_prediction_block(backend, workspace, block, prediction, t)
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_inter_block_residual_rect_into<T: ReconSample>(
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    log2_width: u32,
    log2_height: u32,
    qindex: u32,
    use_tcq: bool,
    use_ddt: bool,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let bit_depth = sink.info().bit_depth();
    let block_size = IntraRectBlockSize::new(
        u8::try_from(log2_width).unwrap_or(u8::MAX),
        u8::try_from(log2_height).unwrap_or(u8::MAX),
    )?;
    if block.eob == 0 {
        return Ok(());
    }
    crate::bitstream::tile_payload::with_residual_scratch(|scratch| {
        crate::test_support::with_auto_backend!(backend => {
            crate::bitstream::tile_payload::reconstruct_inter_coeff_block_residual_rect_into_with(
                backend, sink, scratch, block, plane_id, x, y, block_size, qindex, use_tcq,
                use_ddt, bit_depth,
            )
        })
    })
}

pub(super) const fn invalid_directional_edge_state() -> GeneralIntraResidualError {
    GeneralIntraResidualError::InvalidDirectionalEdgeState
}

pub(super) fn noneighbour_above<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>((1u16 << (bit_depth.bits() - 1)) - 1)
}

pub(crate) fn noneighbour_left<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>((1u16 << (bit_depth.bits() - 1)) + 1)
}

pub(super) fn noneighbour_corner<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>(1u16 << (bit_depth.bits() - 1))
}

fn noneighbour_sample<T: ReconSample>(value: u16) -> T {
    debug_assert!(
        T::try_from_u16(value).is_ok(),
        "§7.13.2.1 no-neighbour fallback {value} does not fit the sample storage type for the active bit depth",
    );
    T::try_from_u16(value).unwrap_or_default()
}

pub(super) fn build_mrl_luma_prediction<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block_size: IntraRectBlockSize,
    blend_secondary: bool,
    mut predict: impl FnMut(
        &CurrentFrameWorkspace<T>,
        bool,
        &mut [T],
    ) -> core::result::Result<(), GeneralIntraResidualError>,
) -> core::result::Result<Vec<T>, GeneralIntraResidualError> {
    let mut prediction = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Primary,
        PlaneId::Y,
        block_size.sample_count(),
    )?;
    predict(workspace, false, &mut prediction)?;
    if blend_secondary && (block_size.width() != 4 || block_size.height() != 4) {
        let mut secondary = workspace.take_intra_prediction_buffer(
            IntraPredictionScratchBuffer::Secondary,
            PlaneId::Y,
            block_size.sample_count(),
        )?;
        let result = predict(workspace, true, &mut secondary).and_then(|()| {
            splot_recon::average_intra_predictions_with(backend, &mut prediction, &secondary)
                .map_err(Into::into)
        });
        workspace
            .recycle_intra_prediction_buffer(IntraPredictionScratchBuffer::Secondary, secondary);
        result?;
    }
    Ok(prediction)
}

pub(crate) fn write_intra_prediction_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    prediction: Vec<T>,
    t: IntraTarget,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let result = commit_intra_prediction(backend, workspace, block, &prediction, t);
    workspace.recycle_intra_prediction_buffer(IntraPredictionScratchBuffer::Primary, prediction);
    result
}

pub(crate) fn predict_intra_in_frame<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    predict: impl FnOnce(&mut [T], usize) -> core::result::Result<(), GeneralIntraResidualError>,
) -> core::result::Result<bool, GeneralIntraResidualError> {
    let predicted = workspace.with_rect_block_rows_mut(t.plane_id, t.x, t.y, t.size, |rows| {
        let (samples, stride) = rows.prediction_target();
        #[cfg(not(feature = "block-evidence"))]
        {
            predict(samples, stride)
        }
        #[cfg(feature = "block-evidence")]
        {
            let predicted = predict(samples, stride);
            if predicted.is_ok()
                && let Some(rect) = stages::block_rect(t.x, t.y, t.size)
            {
                stages::transform_samples(
                    DecodeStage::Prediction,
                    t.plane_id,
                    Some(rect),
                    true,
                    |x, y| {
                        samples
                            .get(y * stride + x)
                            .map(|value| i32::from(value.to_u16()))
                    },
                );
                if block.eob == 0 {
                    stages::skip_residual(t.plane_id, Some(rect));
                }
            }
            predicted
        }
    })?;
    if predicted.is_none() {
        return Ok(false);
    }
    add_residual_if_nonzero(backend, workspace, block, t)?;
    Ok(true)
}

pub(crate) fn predict_intra_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    predict: impl Fn(&mut [T], usize) -> core::result::Result<(), GeneralIntraResidualError>,
) -> core::result::Result<(), GeneralIntraResidualError> {
    if predict_intra_in_frame(backend, workspace, block, t, &predict)? {
        return Ok(());
    }
    let mut prediction = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Primary,
        t.plane_id,
        t.size.sample_count(),
    )?;
    predict(&mut prediction, t.size.width())?;
    write_intra_prediction_block(backend, workspace, block, prediction, t)
}

pub(crate) fn commit_intra_prediction<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    prediction: &[T],
    t: IntraTarget,
) -> core::result::Result<(), GeneralIntraResidualError> {
    #[cfg(feature = "block-evidence")]
    if let Some(rect) = stages::block_rect(t.x, t.y, t.size) {
        stages::transform_samples(
            DecodeStage::Prediction,
            t.plane_id,
            Some(rect),
            true,
            |x, y| {
                prediction
                    .get(y * t.size.width() + x)
                    .map(|value| i32::from(value.to_u16()))
            },
        );
        if block.eob == 0 {
            stages::skip_residual(t.plane_id, Some(rect));
        }
    }
    if block.eob == 0 {
        return workspace
            .write_rect_block_with(backend, t.plane_id, t.x, t.y, t.size, prediction)
            .map_err(Into::into);
    }
    if reconstruct_general_intra_coeff_block_rect_into_frame_with(
        backend,
        workspace,
        block,
        prediction,
        t.plane_id,
        t.x,
        t.y,
        t.size,
        t.qindex,
        t.use_tcq,
        t.luma_context,
        t.dpcm,
        t.bit_depth,
    )? {
        return Ok(());
    }
    let mut out = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Secondary,
        t.plane_id,
        t.size.sample_count(),
    )?;
    let result = reconstruct_general_intra_coeff_block_rect_with_prediction_into_with(
        backend,
        workspace.kernels(),
        block,
        prediction,
        &mut out,
        t.qindex,
        t.plane_id,
        u32::from(t.size.log2_width()),
        u32::from(t.size.log2_height()),
        t.use_tcq,
        t.luma_context,
        t.dpcm,
        t.bit_depth,
        #[cfg(feature = "block-evidence")]
        Some((t.x, t.y)),
    )
    .and_then(|()| {
        workspace
            .write_rect_block_with(backend, t.plane_id, t.x, t.y, t.size, &out)
            .map_err(Into::into)
    });
    workspace.recycle_intra_prediction_buffer(IntraPredictionScratchBuffer::Secondary, out);
    result
}
