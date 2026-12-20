// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.30 inter-intra prediction: per-plane intra predictors built from reconstructed neighbour edges.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, InterIntraMode, IntraCardinalDirection, IntraDcEdges,
    IntraDirectionalAngleEdges, IntraRectBlockSize, IntraSmoothMode, PlaneId as ReconPlaneId,
    PlaneMut, ReconError, ReconSample, predict_intra_cardinal_directional_rect_into,
    predict_intra_dc_rect_value, predict_intra_ibp_dc_rect_into_with,
};

use super::super::{PlacedInterBlock, mc};
use super::MI_SIZE;
use crate::Result;
use crate::bitstream::tile_payload::{GeneralIntraResidualError, TileBlockDecodedState};
use crate::error::{DecodeError, DecodeHeaderStateError};
use crate::pipeline::reconstruct::{
    SmoothIntraPredictionRequest, predict_intra_smooth_over_available_edges_into,
};

inter_structs! {
    #[derive(Clone, Copy, Debug)] pub(super) struct InterIntraPlanePrediction {
        pub(super) plane: ReconPlaneId, pub(super) sub_x: u32, pub(super) sub_y: u32,
        pub(super) x: usize, pub(super) y: usize, pub(super) size: IntraRectBlockSize, sample_start: usize,
    }
    #[derive(Debug)] pub struct InterIntraScratch[T] {
        planes: [Option<InterIntraPlanePrediction>; 3], plane_count: usize, samples: Vec<T>, fallback_edge: Vec<T>,
    }
}

impl<T> Default for InterIntraScratch<T> {
    fn default() -> Self {
        Self {
            planes: [None; 3],
            plane_count: 0,
            samples: Vec::new(),
            fallback_edge: Vec::new(),
        }
    }
}

impl<T> InterIntraScratch<T> {
    inter_fns! {
        pub(super) fn planes(&self) -> impl Iterator<Item = (InterIntraPlanePrediction, &[T])> => self.planes[..self.plane_count].iter().flatten().map(|p| (*p, &self.samples[p.sample_start..p.sample_start + p.size.sample_count()]));
        fn reset(&mut self) => { self.plane_count = 0; self.samples.clear(); self.fallback_edge.clear(); };
    }

    #[cfg(test)]
    pub(super) fn storage_identity(&self) -> [(usize, usize); 2] {
        [
            (self.samples.as_ptr() as usize, self.samples.capacity()),
            (
                self.fallback_edge.as_ptr() as usize,
                self.fallback_edge.capacity(),
            ),
        ]
    }
}

inter_fns! {
    fn interintra_cardinal_edge['a, T: ReconSample](vertical: bool, edges: IntraDcEdges<'a, T>, len: usize, bit_depth: BitDepth, fallback: &'a mut Vec<T>) -> splot_recon::Result<&'a [T]> => {
        if let Some(edge) = if vertical { edges.above_samples() } else { edges.left_samples() } { return Ok(edge); }
        let other = if vertical { edges.left_samples() } else { edges.above_samples() };
        let midpoint = 1u16 << (u32::from(bit_depth.bits()) - 1);
        let fill = other.and_then(|e| e.first().copied()).map_or_else(|| T::try_from_u16(if vertical { midpoint - 1 } else { midpoint + 1 }), Ok)?;
        fallback.clear();
        fallback.resize(len, fill);
        Ok(fallback)
    };

    #[expect(clippy::too_many_arguments)]
    pub(super) fn predict_interintra_planes[T: ReconSample](
        backend: SimdBackend, scratch: &mut InterIntraScratch<T>, workspace: &CurrentFrameWorkspace<T>,
        placed: &PlacedInterBlock, block_decoded: &TileBlockDecodedState, mode: InterIntraMode,
        enable_ibp: bool, bit_depth: BitDepth,
    ) -> Result<()> => {
        scratch.reset();
        for (plane, sub_x, sub_y) in mc::mc_planes(workspace.info().pixel_format()) {
            if plane != ReconPlaneId::Y && !placed.interintra_chroma { continue; }
            let (lx, ly, lw, lh) = if plane == ReconPlaneId::Y {
                (placed.luma_x(), placed.luma_y(), placed.luma_w(), placed.luma_h())
            } else {
                (placed.chroma_luma_x(), placed.chroma_luma_y(), placed.chroma_luma_w(), placed.chroma_luma_h())
            };
            let (x, y, w, h) = (lx >> sub_x, ly >> sub_y, lw >> sub_x, lh >> sub_y);
            if !w.is_power_of_two() || !h.is_power_of_two() { return Err(DecodeHeaderStateError::InvalidBlockGeometry.into()); }
            let log2_w = u8::try_from(w.trailing_zeros()).map_err(|_| DecodeHeaderStateError::InvalidBlockGeometry)?;
            let log2_h = u8::try_from(h.trailing_zeros()).map_err(|_| DecodeHeaderStateError::InvalidBlockGeometry)?;
            let size = IntraRectBlockSize::new(log2_w, log2_h).map_err(|_| DecodeHeaderStateError::InvalidBlockGeometry)?;
            let edges = workspace.intra_dc_edges_for_rect(plane, x, y, size).map_err(|e| match e {
                ReconError::WorkspaceRectOutOfBounds { .. } => DecodeError::from(DecodeHeaderStateError::InvalidBlockGeometry),
                _ => DecodeError::from(e),
            })?;
            let avail = placed.interintra_edges[usize::from(plane != ReconPlaneId::Y)];
            let dc_edges = IntraDcEdges::new(avail.left.then(|| edges.left_samples()).flatten(), avail.above.then(|| edges.above_samples()).flatten());
            let sample_start = scratch.samples.len();
            let sample_end = sample_start.checked_add(size.sample_count()).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
            scratch.samples.resize(sample_end, T::default());
            let samples = &mut scratch.samples[sample_start..];
            match mode {
                InterIntraMode::Dc if enable_ibp && !(w == 4 && h == 4) => predict_intra_ibp_dc_rect_into_with(backend, bit_depth, size, dc_edges, PlaneMut::new(samples, w, w, h).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?)?,
                InterIntraMode::Dc => samples.fill(predict_intra_dc_rect_value(bit_depth, size, dc_edges)?),
                InterIntraMode::Vertical | InterIntraMode::Horizontal => {
                    let vertical = mode == InterIntraMode::Vertical;
                    let edge = interintra_cardinal_edge(vertical, dc_edges, if vertical { w } else { h }, bit_depth, &mut scratch.fallback_edge)?;
                    let (dir, prep) = if vertical { (IntraCardinalDirection::Vertical, IntraDirectionalAngleEdges::above(edge)) } else { (IntraCardinalDirection::Horizontal, IntraDirectionalAngleEdges::left(edge)) };
                    predict_intra_cardinal_directional_rect_into(bit_depth, size, dir, prep, PlaneMut::new(samples, w, w, h).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?)?;
                }
                InterIntraMode::Smooth => {
                    let sb_mask = block_decoded.sb_size4().saturating_sub(1);
                    let (x4, y4, w4, h4) = (((lx / MI_SIZE) & sb_mask) >> sub_x, ((ly / MI_SIZE) & sb_mask) >> sub_y, (w / MI_SIZE).max(1), (h / MI_SIZE).max(1));
                    let (available_left_samples, available_above_samples) = avail.available_sample_limits();
                    let (num4_above_right, num4_below_left) = crate::tile::block_context::normalize_intra_corner_counts(
                        plane, u32::from(log2_w), u32::from(log2_h),
                        block_decoded.count_top_right_avail(plane.index(), x4, y4, w4),
                        block_decoded.count_bottom_left_avail(plane.index(), x4, y4, h4),
                    );
                    predict_intra_smooth_over_available_edges_into(
                        backend, workspace,
                        SmoothIntraPredictionRequest { plane_id: plane, x, y, block_size: size, mode: IntraSmoothMode::Smooth, available_left_samples, available_above_samples, num4_above_right, num4_below_left, bit_depth },
                        samples,
                    ).map_err(|e| match e {
                        GeneralIntraResidualError::Reconstruct { source } => DecodeError::from(source),
                        _ => DecodeHeaderStateError::InvalidBlockGeometry.into(),
                    })?;
                }
            }
            scratch.planes[scratch.plane_count] = Some(InterIntraPlanePrediction { plane, sub_x, sub_y, x, y, size, sample_start });
            scratch.plane_count += 1;
        }
        Ok(())
    };
}
