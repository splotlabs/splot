// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Middle directional, two-sided MRL, and cardinal neighbour intra entries.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDirectionalAngleEdges,
    IntraMiddleDirectionalAngle, IntraMiddleDirectionalAngleEdges,
    IntraMiddleDirectionalAngleIdifEdges, IntraMiddleDirectionalAngleIdifMrlEdges,
    IntraRectBlockSize, PlaneId, ReconSample, predict_intra_cardinal_directional_rect_into,
    predict_intra_middle_directional_angle_rect_idif_into_with,
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with,
    predict_intra_middle_directional_angle_rect_into_with,
};

use super::one_sided::{
    IdifEdge, OneSidedEdgeFilter, OneSidedMrl, finalize_one_sided_idif_edge, gather_column_clamped,
    gather_row_clamped,
};
use super::sink::{
    IntraEdgeAvailability, IntraTarget, build_mrl_luma_prediction, invalid_directional_edge_state,
    noneighbour_above, noneighbour_corner, noneighbour_left, predict_intra_block,
    write_intra_prediction_block,
};
use super::smooth::fill_edge_from_neighbour;
use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError};

const TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY: usize = 128 + 3 + 4;

type TwoSidedMiddleIdifEdge<T> = IdifEdge<T, TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY>;
type MiddleEdge<T> = IdifEdge<T, 65>;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TwoSidedMiddleEdgeFilters {
    pub above: OneSidedEdgeFilter,
    pub left: OneSidedEdgeFilter,
}

pub(crate) fn reconstruct_middle_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    p_angle: u16,
    availability: IntraEdgeAvailability,
    filters: TwoSidedMiddleEdgeFilters,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (width, height) = (t.size.width(), t.size.height());
    let angle = IntraMiddleDirectionalAngle::try_from_p_angle(p_angle)?;
    let (left_idif, above_idif) = if availability.left && availability.above && t.x > 0 && t.y > 0 {
        let (left_col, above_row) = (t.x - 1, t.y - 1);
        let storage = workspace.plane(t.plane_id)?.storage_size();
        let max_x = storage.width().saturating_sub(1);
        let max_y = storage
            .height()
            .checked_sub(1)
            .ok_or_else(invalid_directional_edge_state)?;
        let corner = workspace.reconstructed_sample(t.plane_id, left_col, above_row)?;
        let above_idif =
            build_two_sided_middle_idif_edge(backend, width, filters.above, corner, |edge| {
                gather_row_clamped(workspace, t.plane_id, (t.x, above_row), max_x, edge)
            })?;
        let left_idif =
            build_two_sided_middle_idif_edge(backend, height, filters.left, corner, |edge| {
                gather_column_clamped(workspace, t.plane_id, (left_col, t.y), max_y, edge)
            })?;
        (left_idif, above_idif)
    } else {
        let mut edges = splot_recon::CurrentFrameIntraEdges::default();
        workspace.intra_dc_edges_for_rect_into(t.plane_id, t.x, t.y, t.size, &mut edges)?;
        let left_samples = availability.left.then(|| edges.left_samples()).flatten();
        let above_samples = availability.above.then(|| edges.above_samples()).flatten();
        if (availability.left && left_samples.is_none())
            || (availability.above && above_samples.is_none())
        {
            return Err(GeneralIntraResidualError::InvalidDirectionalEdgeState);
        }
        let (left, above) = build_directional_middle_rect_edges(
            left_samples,
            above_samples,
            availability,
            width,
            height,
            t.bit_depth,
        )?;
        let make = |present: bool, src: &MiddleEdge<T>, len: usize, filter: OneSidedEdgeFilter| {
            if present {
                build_two_sided_middle_idif_edge(backend, len, filter, src[0], |edge| {
                    edge.copy_from_slice(&src[1..=len]); // splot-copy-ok: seed a bounded IDIF edge from prepared samples
                    Ok(())
                })
            } else {
                extend_one_middle_idif_edge(src, t.bit_depth)
            }
        };
        (
            make(availability.left, &left, height, filters.left)?,
            make(availability.above, &above, width, filters.above)?,
        )
    };
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        if matches!(t.plane_id, PlaneId::Y) {
            predict_intra_middle_directional_angle_rect_idif_into_with(
                backend,
                t.bit_depth,
                t.size,
                angle,
                IntraMiddleDirectionalAngleIdifEdges::both(&left_idif, &above_idif),
                output,
                stride,
            )?;
        } else {
            predict_intra_middle_directional_angle_rect_into_with(
                backend,
                t.bit_depth,
                t.size,
                angle,
                IntraMiddleDirectionalAngleEdges::both(
                    &left_idif[1..height + 2],
                    &above_idif[1..width + 2],
                ),
                output,
                stride,
            )?;
        }
        Ok(())
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_middle_luma_mrl_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    p_angle: u16,
    mrl: OneSidedMrl,
    is_sb_boundary: bool,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let prediction = build_mrl_luma_prediction(
        backend,
        workspace,
        t.size,
        mrl.secondary_mrl,
        |ws, secondary, prediction| {
            let (mrl_idx, above_idx, sb_edge) = if secondary {
                (0, 0, false)
            } else {
                (mrl.mrl_index, mrl.above_mrl_index, is_sb_boundary)
            };
            predict_two_sided_middle_luma_mrl_into(
                backend,
                ws,
                p_angle,
                (t.x, t.y),
                t.size,
                (mrl_idx, above_idx),
                sb_edge,
                availability,
                t.bit_depth,
                prediction,
            )
        },
    )?;
    write_intra_prediction_block(backend, workspace, block, prediction, t)
}

#[expect(clippy::too_many_arguments)]
fn predict_two_sided_middle_luma_mrl_into<T: ReconSample>(
    backend: SimdBackend,
    workspace: &CurrentFrameWorkspace<T>,
    p_angle: u16,
    (x, y): (usize, usize),
    block_size: IntraRectBlockSize,
    (mrl_index, above_mrl_index): (usize, usize),
    is_sb_boundary: bool,
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
    prediction: &mut [T],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (width, height) = (block_size.width(), block_size.height());
    let angle = IntraMiddleDirectionalAngle::try_from_p_angle(p_angle)?;
    let above_row = || {
        y.checked_sub(1)
            .and_then(|r| r.checked_sub(above_mrl_index))
            .ok_or_else(invalid_directional_edge_state)
    };
    let left_col = || {
        x.checked_sub(1)
            .and_then(|c| c.checked_sub(mrl_index))
            .ok_or_else(invalid_directional_edge_state)
    };
    let (above_idif, left_idif) = match (availability.above, availability.left) {
        (true, have_left) => {
            let ar = above_row()?;
            let limit = clamped_limit(workspace, PlaneId::Y, x, width, true)?;
            let above = build_middle_mrl_idif(
                width,
                mrl_index,
                |neg| {
                    if have_left {
                        let first = x
                            .checked_sub(neg.len())
                            .ok_or_else(invalid_directional_edge_state)?;
                        gather_row_clamped(workspace, PlaneId::Y, (first, ar), x - 1, neg)?;
                    } else {
                        neg.fill(workspace.reconstructed_sample(PlaneId::Y, x, ar)?);
                    }
                    Ok(())
                },
                |pos| {
                    Ok(gather_row_clamped(
                        workspace,
                        PlaneId::Y,
                        (x, ar),
                        limit,
                        pos,
                    )?)
                },
            )?;
            let left = if have_left {
                let lc = left_col()?;
                let lim = clamped_limit(workspace, PlaneId::Y, y, height, false)?;
                build_middle_mrl_idif(
                    height,
                    mrl_index,
                    |neg| {
                        let a = y
                            .checked_sub(1)
                            .ok_or_else(invalid_directional_edge_state)?;
                        if is_sb_boundary {
                            neg.fill(workspace.reconstructed_sample(PlaneId::Y, lc, a)?);
                        } else {
                            let first = y
                                .checked_sub(neg.len())
                                .ok_or_else(invalid_directional_edge_state)?;
                            gather_column_clamped(workspace, PlaneId::Y, (lc, first), a, neg)?;
                        }
                        Ok(())
                    },
                    |pos| {
                        Ok(gather_column_clamped(
                            workspace,
                            PlaneId::Y,
                            (lc, y),
                            lim,
                            pos,
                        )?)
                    },
                )?
            } else {
                let seed = workspace.reconstructed_sample(PlaneId::Y, x, ar)?;
                filled_middle_mrl_idif(height, mrl_index, seed, seed)?
            };
            (above, left)
        }
        (false, true) => {
            let lc = left_col()?;
            let seed = workspace.reconstructed_sample(PlaneId::Y, lc, y)?;
            let lim = clamped_limit(workspace, PlaneId::Y, y, height, false)?;
            (
                filled_middle_mrl_idif(width, mrl_index, seed, seed)?,
                build_middle_mrl_idif(
                    height,
                    mrl_index,
                    |neg| {
                        neg.fill(seed);
                        Ok(())
                    },
                    |pos| {
                        Ok(gather_column_clamped(
                            workspace,
                            PlaneId::Y,
                            (lc, y),
                            lim,
                            pos,
                        )?)
                    },
                )?,
            )
        }
        (false, false) => {
            let corner = noneighbour_corner::<T>(bit_depth);
            (
                filled_middle_mrl_idif(
                    width,
                    mrl_index,
                    corner,
                    noneighbour_above::<T>(bit_depth),
                )?,
                filled_middle_mrl_idif(
                    height,
                    mrl_index,
                    corner,
                    noneighbour_left::<T>(bit_depth),
                )?,
            )
        }
    };
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with(
        backend,
        bit_depth,
        block_size,
        angle,
        IntraMiddleDirectionalAngleIdifMrlEdges::both(&left_idif, &above_idif),
        mrl_index,
        prediction,
        width,
    )?;
    Ok(())
}

fn clamped_limit<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
    start: usize,
    side: usize,
    row: bool,
) -> core::result::Result<usize, GeneralIntraResidualError> {
    let storage = workspace.plane(plane_id)?.storage_size();
    let len = if row {
        storage.width()
    } else {
        storage.height()
    };
    let max = len
        .checked_sub(1)
        .ok_or_else(invalid_directional_edge_state)?;
    Ok(start.saturating_add(side.saturating_sub(1)).min(max))
}

fn filled_middle_mrl_idif<T: ReconSample>(
    side: usize,
    mrl_index: usize,
    negative: T,
    positive: T,
) -> core::result::Result<TwoSidedMiddleIdifEdge<T>, GeneralIntraResidualError> {
    build_middle_mrl_idif(
        side,
        mrl_index,
        |run| {
            run.fill(negative);
            Ok(())
        },
        |run| {
            run.fill(positive);
            Ok(())
        },
    )
}

fn build_middle_mrl_idif<T: ReconSample>(
    side: usize,
    mrl_index: usize,
    negative: impl FnOnce(&mut [T]) -> core::result::Result<(), GeneralIntraResidualError>,
    positive: impl FnOnce(&mut [T]) -> core::result::Result<(), GeneralIntraResidualError>,
) -> core::result::Result<TwoSidedMiddleIdifEdge<T>, GeneralIntraResidualError> {
    let len = side
        .checked_add(mrl_index)
        .and_then(|v| v.checked_add(4))
        .ok_or_else(invalid_directional_edge_state)?;
    let mut edge = TwoSidedMiddleIdifEdge::new(len)?;
    let (head, rest) = edge.split_at_mut(2 + mrl_index);
    negative(&mut head[1..])?;
    positive(rest)?;
    edge[0] = edge[1];
    Ok(edge)
}

fn build_two_sided_middle_idif_edge<T: ReconSample>(
    backend: SimdBackend,
    side: usize,
    edge_filter: OneSidedEdgeFilter,
    corner: T,
    in_edge: impl FnOnce(&mut [T]) -> core::result::Result<(), splot_recon::ReconError>,
) -> core::result::Result<TwoSidedMiddleIdifEdge<T>, GeneralIntraResidualError> {
    let max_base = side
        .checked_sub(1)
        .ok_or_else(invalid_directional_edge_state)?;
    let mut edge = TwoSidedMiddleIdifEdge::new(
        side.checked_add(4)
            .ok_or_else(invalid_directional_edge_state)?,
    )?;
    edge[1] = corner;
    in_edge(&mut edge[2..side + 2])?;
    finalize_one_sided_idif_edge(backend, &mut edge, max_base, edge_filter)?;
    Ok(edge)
}

pub(crate) fn reconstruct_cardinal_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    direction: IntraCardinalDirection,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let mut edges = splot_recon::CurrentFrameIntraEdges::default();
    workspace.intra_dc_edges_for_rect_into(t.plane_id, t.x, t.y, t.size, &mut edges)?;
    let above = availability.above.then(|| edges.above_samples()).flatten();
    let left = availability.left.then(|| edges.left_samples()).flatten();
    let mut synth = [T::default(); 128];
    let cardinal_edges = match direction {
        IntraCardinalDirection::Vertical => {
            IntraDirectionalAngleEdges::above(super::first_block::synth_edge(
                above,
                left,
                noneighbour_above(t.bit_depth),
                t.size.width(),
                &mut synth,
            )?)
        }
        IntraCardinalDirection::Horizontal => {
            IntraDirectionalAngleEdges::left(super::first_block::synth_edge(
                left,
                above,
                noneighbour_left(t.bit_depth),
                t.size.height(),
                &mut synth,
            )?)
        }
    };
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        predict_intra_cardinal_directional_rect_into(
            t.bit_depth,
            t.size,
            direction,
            cardinal_edges,
            output,
            stride,
        )
        .map_err(Into::into)
    })
}

fn build_directional_middle_rect_edges<T: ReconSample>(
    left_neighbour: Option<&[T]>,
    above_neighbour: Option<&[T]>,
    availability: IntraEdgeAvailability,
    width: usize,
    height: usize,
    bit_depth: BitDepth,
) -> core::result::Result<(MiddleEdge<T>, MiddleEdge<T>), GeneralIntraResidualError> {
    let mut left = MiddleEdge::new(height + 1)?;
    let mut above = MiddleEdge::new(width + 1)?;
    let (fill_above, fill_left) = (
        noneighbour_above::<T>(bit_depth),
        noneighbour_left::<T>(bit_depth),
    );
    let left_samples = left_neighbour.unwrap_or(&[]);
    let above_samples = above_neighbour.unwrap_or(&[]);
    match (availability.left, availability.above) {
        (true, true) => return Err(GeneralIntraResidualError::InvalidDirectionalEdgeState),
        (false, true) => {
            left.fill(above_samples.first().copied().unwrap_or(fill_above));
            above[0] = left[0];
            fill_edge_from_neighbour(above_samples, &mut above[1..], fill_above);
        }
        (true, false) => {
            above.fill(left_samples.first().copied().unwrap_or(fill_left));
            left[0] = above[0];
            fill_edge_from_neighbour(left_samples, &mut left[1..], fill_left);
        }
        (false, false) => {
            left.fill(fill_left);
            above.fill(fill_above);
            left[0] = noneighbour_corner::<T>(bit_depth);
            above[0] = left[0];
        }
    }
    Ok((left, above))
}

fn extend_one_middle_idif_edge<T: ReconSample>(
    edge: &[T],
    bit_depth: BitDepth,
) -> core::result::Result<TwoSidedMiddleIdifEdge<T>, GeneralIntraResidualError> {
    let corner = edge
        .first()
        .copied()
        .unwrap_or(noneighbour_corner::<T>(bit_depth));
    let last = edge.last().copied().unwrap_or(corner);
    let len = edge
        .len()
        .checked_add(3)
        .ok_or_else(invalid_directional_edge_state)?;
    let mut out = TwoSidedMiddleIdifEdge::new(len)?;
    out[0] = corner;
    out[1..=edge.len()].copy_from_slice(edge);
    out[len - 2] = last;
    out[len - 1] = last;
    Ok(out)
}
