// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Prediction and residual reconstruction handoffs for decoded frames.

mod directional;

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DpcmDirection, IntraBlockFrame, IntraDcEdges, IntraDipEdges,
    IntraPaethEdges, IntraPredictionScratchBuffer, IntraRectBlockSize, IntraSmoothEdges,
    IntraSmoothFrameRequest, IntraSmoothMode, PlaneId, PlaneRect, ReconError, ReconSample,
    predict_intra_dc_rect_value, predict_intra_dip_rect_into_with,
    predict_intra_ibp_dc_rect_into_with, predict_intra_paeth_rect_into_with,
    predict_intra_smooth_rect_into_with,
};
#[cfg(test)]
use splot_recon::{CurrentFrameSurface, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize};

#[cfg(test)]
use crate::Result;
#[cfg(test)]
use crate::bitstream::tile_payload::LumaCoeffBlock;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaPalette, LumaTransformTypeContext,
    add_general_intra_coeff_block_residual_in_place_with,
    reconstruct_general_intra_coeff_block_rect_into_frame_with,
    reconstruct_general_intra_coeff_block_rect_with_prediction_into_with,
};

pub(crate) use crate::prediction::chroma::cfl::reconstruct_general_intra_chroma_cfl_block_into;
pub(crate) use directional::*;

const MI_SIZE: usize = 4;
const MAX_DIP_EDGE_SAMPLES: usize = 80;
const SMOOTH_EDGE_CAPACITY: usize = 65;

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
    #[inline]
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

    #[inline]
    pub(crate) const fn with_luma(
        mut self,
        use_tcq: bool,
        luma_context: Option<LumaTransformTypeContext>,
    ) -> Self {
        self.use_tcq = use_tcq;
        self.luma_context = luma_context;
        self
    }

    #[inline]
    pub(crate) const fn with_dpcm(mut self, dpcm: Option<DpcmDirection>) -> Self {
        self.dpcm = dpcm;
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SmoothIntraPredictionRequest {
    pub(crate) plane_id: PlaneId,
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) block_size: IntraRectBlockSize,
    pub(crate) mode: IntraSmoothMode,
    pub(crate) available_left_samples: Option<usize>,
    pub(crate) available_above_samples: Option<usize>,
    pub(crate) num4_above_right: usize,
    pub(crate) num4_below_left: usize,
    pub(crate) bit_depth: BitDepth,
}

#[cfg(test)]
pub(crate) fn new_general_intra_workspace<T: ReconSample>(
    luma_width: usize,
    luma_height: usize,
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
) -> Result<CurrentFrameWorkspace<T>> {
    let luma_rect = PlaneRect::new(0, 0, luma_width, luma_height)?;
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        pixel_format,
        PlaneSize::new(luma_width, luma_height)?,
        luma_rect,
    )?;
    Ok(CurrentFrameWorkspace::<T>::new(info, T::default())?)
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

const fn invalid_directional_edge_state() -> GeneralIntraResidualError {
    GeneralIntraResidualError::InvalidDirectionalEdgeState
}

fn noneighbour_sample<T: ReconSample>(value: u16) -> T {
    debug_assert!(
        T::try_from_u16(value).is_ok(),
        "§7.13.2.1 no-neighbour fallback {value} does not fit the sample storage type for the active bit depth",
    );
    T::try_from_u16(value).unwrap_or_default()
}

fn noneighbour_above<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>((1u16 << (bit_depth.bits() - 1)) - 1)
}

pub(crate) fn noneighbour_left<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>((1u16 << (bit_depth.bits() - 1)) + 1)
}

fn noneighbour_corner<T: ReconSample>(bit_depth: BitDepth) -> T {
    noneighbour_sample::<T>(1u16 << (bit_depth.bits() - 1))
}

fn fill_edge_from_neighbour<T: ReconSample>(samples: &[T], edge: &mut [T], fallback: T) {
    let copied = samples.len().min(edge.len());
    let (head, tail) = edge.split_at_mut(copied);
    head.copy_from_slice(&samples[..copied]); // splot-copy-ok: intra edge from its neighbour
    tail.fill(samples.last().copied().unwrap_or(fallback));
}

pub(crate) fn synth_edge<'a, T: ReconSample>(
    primary: Option<&'a [T]>,
    fallback: Option<&[T]>,
    default_fill: T,
    len: usize,
    synth: &'a mut [T; 128],
) -> core::result::Result<&'a [T], GeneralIntraResidualError> {
    if let Some(edge) = primary {
        return edge.get(..len).ok_or_else(invalid_directional_edge_state);
    }
    let fill = fallback
        .and_then(|e| e.first().copied())
        .unwrap_or(default_fill);
    synth[..len.min(128)].fill(fill);
    synth.get(..len).ok_or_else(invalid_directional_edge_state)
}

fn stored_run<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
    (x, y): (usize, usize),
    (width, height): (usize, usize),
) -> Option<&[T]> {
    let plane = workspace.plane(plane_id).ok()?;
    let storage = plane.storage_size();
    if x + width > storage.width() || y + height > storage.height() {
        return None;
    }
    let stride = plane.stride_samples();
    let start = y.checked_sub(plane.origin_y())? * stride + x;
    plane
        .samples()
        .get(start..start + (height - 1) * stride + width)
}

fn gather_row_clamped<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
    (x, y): (usize, usize),
    limit: usize,
    out: &mut [T],
) -> core::result::Result<(), ReconError> {
    let Some(last) = out.len().checked_sub(1) else {
        return Ok(());
    };
    let first = x.min(limit);
    let width = x.saturating_add(last).min(limit) - first + 1;
    let fill_row = |row: &[T], out: &mut [T]| {
        let (copied, filled) = out.split_at_mut(width.min(out.len()));
        copied.copy_from_slice(&row[..copied.len()]); // splot-copy-ok: gather a bounded intra edge run
        if let Some(&fill) = row.get(width - 1) {
            filled.fill(fill);
        }
    };
    if let Some(row) = stored_run(workspace, plane_id, (first, y), (width, 1)) {
        fill_row(row, out);
        return Ok(());
    }
    for row in workspace.rect_rows(plane_id, PlaneRect::new(first, y, width, 1)?)? {
        fill_row(row, out);
    }
    Ok(())
}

fn gather_column_clamped<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
    (x, y): (usize, usize),
    limit: usize,
    out: &mut [T],
) -> core::result::Result<(), ReconError> {
    let Some(last) = out.len().checked_sub(1) else {
        return Ok(());
    };
    let first = y.min(limit);
    let height = y.saturating_add(last).min(limit) - first + 1;
    let (copied, filled) = out.split_at_mut(height.min(out.len()));
    if let Some(column) = stored_run(workspace, plane_id, (x, first), (1, height)) {
        let stride = workspace.plane(plane_id)?.stride_samples();
        for (row, slot) in copied.iter_mut().enumerate() {
            if let Some(&sample) = column.get(row * stride) {
                *slot = sample;
            }
        }
    } else {
        let rows = workspace.rect_rows(plane_id, PlaneRect::new(x, first, 1, height)?)?;
        for (slot, row) in copied.iter_mut().zip(rows) {
            *slot = row[0];
        }
    }
    if let Some(&fill) = copied.last() {
        filled.fill(fill);
    }
    Ok(())
}

#[inline]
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

fn build_mrl_luma_prediction<T: ReconSample>(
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

#[inline]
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

#[inline]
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

pub(crate) fn reconstruct_smooth_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    mode: IntraSmoothMode,
    (num4_above_right, num4_below_left): (usize, usize),
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let request = IntraSmoothFrameRequest {
        size: t.size,
        mode,
        above: availability.above,
        left: availability.left,
        above_right: num4_above_right > 0,
        below_left: num4_below_left > 0,
        bit_depth: t.bit_depth,
    };
    if workspace.predict_intra_smooth_in_frame_with(backend, t.plane_id, t.x, t.y, request)? {
        return add_residual_if_nonzero(backend, workspace, block, t);
    }
    let (available_left_samples, available_above_samples) = availability.available_sample_limits();
    let req = SmoothIntraPredictionRequest {
        plane_id: t.plane_id,
        x: t.x,
        y: t.y,
        block_size: t.size,
        mode,
        available_left_samples,
        available_above_samples,
        num4_above_right,
        num4_below_left,
        bit_depth: t.bit_depth,
    };
    let edges = smooth_prediction_edges(workspace, req)?;
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        predict_smooth_from_edges(backend, req, &edges, output, stride)
    })
}

pub(crate) fn predict_intra_smooth_over_available_edges_into<T: ReconSample>(
    backend: SimdBackend,
    workspace: &CurrentFrameWorkspace<T>,
    request: SmoothIntraPredictionRequest,
    prediction: &mut [T],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let edges = smooth_prediction_edges(workspace, request)?;
    predict_smooth_from_edges(
        backend,
        request,
        &edges,
        prediction,
        request.block_size.width(),
    )
}

fn predict_smooth_from_edges<T: ReconSample>(
    backend: SimdBackend,
    request: SmoothIntraPredictionRequest,
    [left_edge, above_edge]: &[[T; SMOOTH_EDGE_CAPACITY]; 2],
    output: &mut [T],
    stride: usize,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let size = request.block_size;
    let smooth_edges =
        IntraSmoothEdges::new(&left_edge[..=size.height()], &above_edge[..=size.width()]);
    predict_intra_smooth_rect_into_with(
        backend,
        request.bit_depth,
        size,
        request.mode,
        smooth_edges,
        output,
        stride,
    )?;
    Ok(())
}

fn smooth_prediction_edges<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    request: SmoothIntraPredictionRequest,
) -> core::result::Result<[[T; SMOOTH_EDGE_CAPACITY]; 2], GeneralIntraResidualError> {
    let (width, height) = (request.block_size.width(), request.block_size.height());
    let mut edges = splot_recon::CurrentFrameIntraEdges::default();
    workspace.intra_dc_edges_for_rect_into(
        request.plane_id,
        request.x,
        request.y,
        request.block_size,
        &mut edges,
    )?;
    let left_len = request
        .available_left_samples
        .unwrap_or_else(|| edges.left_samples().map_or(0, <[T]>::len));
    let above_len = request
        .available_above_samples
        .unwrap_or_else(|| edges.above_samples().map_or(0, <[T]>::len));
    let left = edges.left_samples().map(|s| &s[..left_len.min(s.len())]);
    let above = edges.above_samples().map(|s| &s[..above_len.min(s.len())]);
    let storage = workspace.plane(request.plane_id)?.storage_size();
    let corner_far = |cond: bool,
                      (sx, sy): (usize, usize)|
     -> core::result::Result<Option<T>, GeneralIntraResidualError> {
        if cond && sx < storage.width() && sy < storage.height() {
            Ok(Some(workspace.reconstructed_sample(
                request.plane_id,
                sx,
                sy,
            )?))
        } else {
            Ok(None)
        }
    };
    let above_right = match request.y.checked_sub(1) {
        Some(sy) => corner_far(
            above_len >= width
                && above.is_some_and(|s| !s.is_empty())
                && request.num4_above_right > 0,
            (request.x.saturating_add(width), sy),
        )?,
        None => None,
    };
    let bottom_left = match request.x.checked_sub(1) {
        Some(sx) => corner_far(
            left_len >= height
                && left.is_some_and(|s| !s.is_empty())
                && request.num4_below_left > 0,
            (sx, request.y.saturating_add(height)),
        )?,
        None => None,
    };
    let (mut left_edge, mut above_edge) = (
        [T::default(); SMOOTH_EDGE_CAPACITY],
        [T::default(); SMOOTH_EDGE_CAPACITY],
    );
    let (fb_left, fb_above) = (
        noneighbour_left::<T>(request.bit_depth),
        noneighbour_above::<T>(request.bit_depth),
    );
    let fill_side = |edge: &mut [T],
                     primary: Option<&[T]>,
                     other: Option<&[T]>,
                     len: usize,
                     copy_fb: T,
                     empty_fb: T| {
        if let Some(s) = primary.filter(|s| !s.is_empty()) {
            fill_edge_from_neighbour(s, &mut edge[..(len + 1).min(SMOOTH_EDGE_CAPACITY)], copy_fb);
        } else {
            edge.fill(
                other
                    .filter(|s| !s.is_empty())
                    .and_then(|s| s.first().copied())
                    .unwrap_or(empty_fb),
            );
        }
    };
    fill_side(&mut left_edge, left, above, height, fb_left, fb_left);
    fill_side(&mut above_edge, above, left, width, fb_left, fb_above);
    if let Some(s) = above_right {
        above_edge[width] = s;
    }
    if let Some(s) = bottom_left {
        left_edge[height] = s;
    }
    Ok([left_edge, above_edge])
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_luma_dip_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    dip_mode: u8,
    dip_transpose: bool,
    (num4_above_right, num4_below_left): (usize, usize),
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (width, height) = (t.size.width(), t.size.height());
    let mut above_buf = [T::default(); MAX_DIP_EDGE_SAMPLES];
    let mut left_buf = [T::default(); MAX_DIP_EDGE_SAMPLES];
    let (above_len, left_len) = (width + (width >> 2), height + (height >> 2));
    let readable = (
        (width + num4_above_right * MI_SIZE).min(above_len),
        (height + num4_below_left * MI_SIZE).min(left_len),
    );
    let in_frame = workspace.with_intra_block_frame(PlaneId::Y, t.x, t.y, t.size, |frame| {
        let Some((left, top_left)) = gather_dip_edges(
            frame,
            availability,
            readable,
            t.bit_depth,
            [&mut above_buf[..above_len], &mut left_buf[..left_len]],
        ) else {
            return Ok(false);
        };
        let (row, output, stride) = frame.above_row_and_target();
        let above = match row.get(..readable.0.min(row.len())) {
            Some(row) if availability.above => row,
            _ => &above_buf[..above_len],
        };
        predict_intra_dip_rect_into_with(
            backend,
            t.bit_depth,
            t.size,
            usize::from(dip_mode),
            dip_transpose,
            IntraDipEdges::new(&left_buf[..left], above, top_left),
            output,
            stride,
        )?;
        Ok::<_, GeneralIntraResidualError>(true)
    })?;
    if in_frame == Some(true) {
        return add_residual_if_nonzero(backend, workspace, block, t);
    }
    let (left, above, top_left) = dip_reference_edges(
        workspace,
        (t.x, t.y),
        (width, height),
        (num4_above_right, num4_below_left),
        availability,
        t.bit_depth,
        &mut above_buf,
        &mut left_buf,
    )?;
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        predict_intra_dip_rect_into_with(
            backend,
            t.bit_depth,
            t.size,
            usize::from(dip_mode),
            dip_transpose,
            IntraDipEdges::new(left, above, top_left),
            output,
            stride,
        )
        .map_err(Into::into)
    })
}

#[expect(clippy::too_many_arguments)]
fn dip_reference_edges<'a, T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    (x, y): (usize, usize),
    (width, height): (usize, usize),
    (num4_above_right, num4_below_left): (usize, usize),
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
    above_buf: &'a mut [T; MAX_DIP_EDGE_SAMPLES],
    left_buf: &'a mut [T; MAX_DIP_EDGE_SAMPLES],
) -> core::result::Result<(&'a [T], &'a [T], T), GeneralIntraResidualError> {
    let (above_len, left_len) = (width + (width >> 2), height + (height >> 2));
    let resolve = |avail: bool, coord: usize| {
        if avail {
            coord.checked_sub(1).map(Some)
        } else {
            Some(None)
        }
    };
    let (above_row, left_col) = resolve(availability.above, y)
        .zip(resolve(availability.left, x))
        .ok_or_else(invalid_directional_edge_state)?;
    let storage = workspace.plane(PlaneId::Y)?.storage_size();
    let collect =
        |above: bool, out: &mut [T]| -> core::result::Result<(), GeneralIntraResidualError> {
            let (fixed, storage_len, start, init_len, extra) = if above {
                (above_row, storage.width(), x, width, num4_above_right)
            } else {
                (left_col, storage.height(), y, height, num4_below_left)
            };
            let fixed = fixed.ok_or_else(invalid_directional_edge_state)?;
            let readable = init_len.saturating_add(extra * MI_SIZE).min(out.len());
            let limit = start
                .checked_add(readable)
                .and_then(|end| end.min(storage_len).checked_sub(1))
                .filter(|&limit| limit >= start)
                .ok_or_else(invalid_directional_edge_state)?;
            if above {
                gather_row_clamped(workspace, PlaneId::Y, (start, fixed), limit, out)?;
            } else {
                gather_column_clamped(workspace, PlaneId::Y, (fixed, start), limit, out)?;
            }
            Ok(())
        };
    let above_slice = above_buf
        .get_mut(..above_len)
        .ok_or_else(invalid_directional_edge_state)?;
    if availability.above {
        collect(true, above_slice)?;
    } else if let Some(lc) = left_col {
        above_slice.fill(workspace.reconstructed_sample(PlaneId::Y, lc, y)?);
    } else {
        above_slice.fill(noneighbour_above::<T>(bit_depth));
    }
    let left_slice = left_buf
        .get_mut(..left_len)
        .ok_or_else(invalid_directional_edge_state)?;
    if availability.left {
        collect(false, left_slice)?;
    } else if let Some(ar) = above_row {
        left_slice.fill(workspace.reconstructed_sample(PlaneId::Y, x, ar)?);
    } else {
        left_slice.fill(noneighbour_left::<T>(bit_depth));
    }
    let top_left = match (above_row, left_col) {
        (Some(ar), Some(lc)) => workspace.reconstructed_sample(PlaneId::Y, lc, ar)?,
        (Some(ar), None) => workspace.reconstructed_sample(PlaneId::Y, x, ar)?,
        (None, Some(lc)) => workspace.reconstructed_sample(PlaneId::Y, lc, y)?,
        (None, None) => noneighbour_corner::<T>(bit_depth),
    };
    Ok((left_slice, above_slice, top_left))
}

fn gather_dip_edges<T: ReconSample>(
    frame: &IntraBlockFrame<'_, T>,
    availability: IntraEdgeAvailability,
    (above_readable, left_readable): (usize, usize),
    bit_depth: BitDepth,
    [above, left]: [&mut [T]; 2],
) -> Option<(usize, T)> {
    let row = frame.above_row();
    let first_above = if availability.above {
        if above_readable.min(row.len()) == 0 {
            return None;
        }
        row.first().copied()
    } else {
        None
    };
    let (left_len, first_left) = if availability.left {
        let readable = left_readable.min(left.len());
        let copied = frame.left_column(&mut left[..readable]);
        if copied < readable.min(frame.left_extent()) || copied == 0 {
            return None;
        }
        (copied, Some(left[0]))
    } else {
        left.fill(first_above.unwrap_or_else(|| noneighbour_left::<T>(bit_depth)));
        (left.len(), None)
    };
    if !availability.above {
        above.fill(first_left.unwrap_or_else(|| noneighbour_above::<T>(bit_depth)));
    }
    let top_left = match (first_above, first_left) {
        (Some(_), Some(_)) => frame.top_left()?,
        (Some(first), None) | (None, Some(first)) => first,
        (None, None) => noneighbour_corner::<T>(bit_depth),
    };
    Some((left_len, top_left))
}

pub(crate) fn reconstruct_paeth_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let mut edges = splot_recon::CurrentFrameIntraEdges::default();
    workspace.intra_dc_edges_for_rect_into(t.plane_id, t.x, t.y, t.size, &mut edges)?;
    let above_samples = availability.above.then(|| edges.above_samples()).flatten();
    let left_samples = availability.left.then(|| edges.left_samples()).flatten();
    let (mut above_synth, mut left_synth) = ([T::default(); 128], [T::default(); 128]);
    let above = synth_edge(
        above_samples,
        left_samples,
        noneighbour_above(t.bit_depth),
        t.size.width(),
        &mut above_synth,
    )?;
    let left = synth_edge(
        left_samples,
        above_samples,
        noneighbour_left(t.bit_depth),
        t.size.height(),
        &mut left_synth,
    )?;
    let top_left = match (above_samples, left_samples) {
        (Some(_), Some(_)) => {
            let (Some(cx), Some(cy)) = (t.x.checked_sub(1), t.y.checked_sub(1)) else {
                return Err(invalid_directional_edge_state());
            };
            workspace.reconstructed_sample(t.plane_id, cx, cy)?
        }
        (Some(edge), None) | (None, Some(edge)) => edge
            .first()
            .copied()
            .unwrap_or_else(|| noneighbour_corner(t.bit_depth)),
        (None, None) => noneighbour_corner(t.bit_depth),
    };
    let kernels = workspace.kernels();
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        predict_intra_paeth_rect_into_with(
            backend,
            kernels,
            t.bit_depth,
            t.size,
            IntraPaethEdges::new(left, above, top_left),
            output,
            stride,
        )
        .map_err(Into::into)
    })
}

#[cfg(test)]
#[path = "reconstruct_tests.rs"]
mod tests;
