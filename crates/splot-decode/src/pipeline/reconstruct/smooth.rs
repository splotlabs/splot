// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Smooth intra prediction entries, edge assembly, and sentinel resolution.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraRectBlockSize, IntraSmoothEdges, IntraSmoothFrameRequest,
    IntraSmoothMode, PlaneId, ReconSample, predict_intra_smooth_rect_into_with,
};

use super::sink::{
    IntraEdgeAvailability, IntraTarget, add_residual_if_nonzero, noneighbour_above,
    noneighbour_left, predict_intra_block,
};
use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError};

const SMOOTH_EDGE_CAPACITY: usize = 65;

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

type SmoothEdgeArrays<T> = [[T; SMOOTH_EDGE_CAPACITY]; 2];

fn predict_smooth_from_edges<T: ReconSample>(
    backend: SimdBackend,
    request: SmoothIntraPredictionRequest,
    [left_edge, above_edge]: &SmoothEdgeArrays<T>,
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
) -> core::result::Result<SmoothEdgeArrays<T>, GeneralIntraResidualError> {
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
    let have_left = left.is_some_and(|s| !s.is_empty());
    let have_above = above.is_some_and(|s| !s.is_empty());
    let storage = workspace.plane(request.plane_id)?.storage_size();
    let above_right = if above_len >= width && have_above && request.num4_above_right > 0 {
        let sx = request.x.saturating_add(width);
        match (storage.width().checked_sub(1), request.y.checked_sub(1)) {
            (Some(max_x), Some(sy)) if sx <= max_x => {
                Some(workspace.reconstructed_sample(request.plane_id, sx, sy)?)
            }
            _ => None,
        }
    } else {
        None
    };
    let bottom_left = if left_len >= height && have_left && request.num4_below_left > 0 {
        let sy = request.y.saturating_add(height);
        match (storage.height().checked_sub(1), request.x.checked_sub(1)) {
            (Some(max_y), Some(sx)) if sy <= max_y => {
                Some(workspace.reconstructed_sample(request.plane_id, sx, sy)?)
            }
            _ => None,
        }
    } else {
        None
    };
    let mut left_edge = [T::default(); SMOOTH_EDGE_CAPACITY];
    let mut above_edge = [T::default(); SMOOTH_EDGE_CAPACITY];
    let fb_left = noneighbour_left::<T>(request.bit_depth);
    let fb_above = noneighbour_above::<T>(request.bit_depth);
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

pub(super) fn fill_edge_from_neighbour<T: ReconSample>(samples: &[T], edge: &mut [T], fallback: T) {
    let copied = samples.len().min(edge.len());
    let (head, tail) = edge.split_at_mut(copied);
    head.copy_from_slice(&samples[..copied]); // splot-copy-ok: intra edge from its neighbour
    tail.fill(samples.last().copied().unwrap_or(fallback));
}
