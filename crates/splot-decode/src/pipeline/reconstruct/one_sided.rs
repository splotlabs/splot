// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One-sided directional, MRL, IBP, and cardinal-MRL intra entries with idif edge builders.

use core::ops::{Deref, DerefMut};

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDirectionalAngle,
    IntraDirectionalAngleEdges, IntraDirectionalAngleIdifEdges, IntraPredictionScratchBuffer,
    IntraRectBlockSize, PlaneId, PlaneRect, ReconError, ReconSample, apply_ibp_dr_blend_rect_with,
    apply_intra_edge_filter_with, filter_intra_edge_corner,
    predict_intra_directional_angle_rect_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with,
};

use super::sink::{
    IntraEdgeAvailability, IntraTarget, build_mrl_luma_prediction, invalid_directional_edge_state,
    noneighbour_above, noneighbour_corner, noneighbour_left, predict_intra_block,
    write_intra_prediction_block,
};
use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError};

const ONE_SIDED_IDIF_EDGE_CAPACITY: usize = 138;

pub(crate) struct IdifEdge<T: ReconSample, const N: usize> {
    samples: [T; N],
    len: usize,
}

pub(crate) type OneSidedIdifEdge<T> = IdifEdge<T, ONE_SIDED_IDIF_EDGE_CAPACITY>;

impl<T: ReconSample, const N: usize> IdifEdge<T, N> {
    pub(crate) fn new(len: usize) -> core::result::Result<Self, GeneralIntraResidualError> {
        if len > N {
            return Err(GeneralIntraResidualError::InvalidDirectionalEdgeState);
        }
        Ok(Self {
            samples: [T::default(); N],
            len,
        })
    }
}

impl<T: ReconSample, const N: usize> Deref for IdifEdge<T, N> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        &self.samples[..self.len]
    }
}

impl<T: ReconSample, const N: usize> DerefMut for IdifEdge<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.samples[..self.len]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OneSidedEdgeFilter {
    pub strength: u8,
    pub num_px: usize,
    pub corner_opposite: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OneSidedMrl {
    pub(crate) mrl_index: usize,
    pub(crate) above_mrl_index: usize,
    pub(crate) secondary_mrl: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct IbpSecondary {
    pub second_angle: u16,
    pub edge_filter: OneSidedEdgeFilter,
    pub num4_far: usize,
}

fn idif_edges<T: ReconSample>(
    above: bool,
    idif: &OneSidedIdifEdge<T>,
) -> IntraDirectionalAngleIdifEdges<'_, T> {
    if above {
        IntraDirectionalAngleIdifEdges::above(idif)
    } else {
        IntraDirectionalAngleIdifEdges::left(idif)
    }
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_one_sided_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    p_angle: u16,
    above: bool,
    num4_far: usize,
    mrl: OneSidedMrl,
    availability: IntraEdgeAvailability,
    edge_filter: OneSidedEdgeFilter,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let is_luma = matches!(t.plane_id, PlaneId::Y);
    if !is_luma && mrl.mrl_index != 0 {
        return Err(GeneralIntraResidualError::InvalidDirectionalEdgeState);
    }
    let angle = IntraDirectionalAngle::try_from_p_angle(p_angle)?;
    let (width, height) = (t.size.width(), t.size.height());
    let build_edge = |ws: &CurrentFrameWorkspace<T>, m: OneSidedMrl, filter: OneSidedEdgeFilter| {
        build_one_sided_idif_edge_for_side(
            backend,
            ws,
            t.plane_id,
            (t.x, t.y),
            (width, height),
            above,
            num4_far,
            (m.mrl_index, if is_luma { m.above_mrl_index } else { 0 }),
            availability,
            t.bit_depth,
            filter,
        )
    };
    if is_luma && mrl.secondary_mrl {
        let prediction = build_mrl_luma_prediction(
            backend,
            workspace,
            t.size,
            true,
            |ws, secondary, output| {
                let m = if secondary {
                    OneSidedMrl::default()
                } else {
                    mrl
                };
                let idif = build_edge(ws, m, OneSidedEdgeFilter::default())?;
                predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
                    backend,
                    t.bit_depth,
                    t.size,
                    angle,
                    idif_edges(above, &idif),
                    m.mrl_index,
                    output,
                    width,
                )?;
                Ok(())
            },
        )?;
        return write_intra_prediction_block(backend, workspace, block, prediction, t);
    }
    let idif = build_edge(workspace, mrl, edge_filter)?;
    predict_intra_block(backend, workspace, block, t, |output, stride| {
        if is_luma {
            predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
                backend,
                t.bit_depth,
                t.size,
                angle,
                idif_edges(above, &idif),
                mrl.mrl_index,
                output,
                stride,
            )?;
        } else {
            let run = &idif[2..2 + width + height];
            let edges = if above {
                IntraDirectionalAngleEdges::above(run)
            } else {
                IntraDirectionalAngleEdges::left(run)
            };
            predict_intra_directional_angle_rect_into_with(
                backend,
                t.bit_depth,
                t.size,
                angle,
                edges,
                output,
                stride,
            )?;
        }
        Ok(())
    })
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_one_sided_ibp_luma_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    p_angle: u16,
    primary_far: usize,
    primary_filter: OneSidedEdgeFilter,
    secondary: IbpSecondary,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (width, height) = (t.size.width(), t.size.height());
    let zone1 = p_angle < 90;
    let ((above_far, above_filter), (left_far, left_filter)) = if zone1 {
        (
            (primary_far, primary_filter),
            (secondary.num4_far, secondary.edge_filter),
        )
    } else {
        (
            (secondary.num4_far, secondary.edge_filter),
            (primary_far, primary_filter),
        )
    };
    let build_side = |above: bool, far: usize, filter: OneSidedEdgeFilter| {
        build_one_sided_idif_edge_for_side(
            backend,
            workspace,
            PlaneId::Y,
            (t.x, t.y),
            (width, height),
            above,
            far,
            (0, 0),
            availability,
            t.bit_depth,
            filter,
        )
    };
    let above_idif = build_side(true, above_far, above_filter)?;
    let left_idif = build_side(false, left_far, left_filter)?;
    let (above, left) = (
        IntraDirectionalAngleIdifEdges::above(&above_idif),
        IntraDirectionalAngleIdifEdges::left(&left_idif),
    );
    let (primary_edges, second_edges) = if zone1 { (above, left) } else { (left, above) };
    let mut primary = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Primary,
        PlaneId::Y,
        width * height,
    )?;
    predict_intra_directional_angle_rect_one_sided_idif_into_with(
        backend,
        t.bit_depth,
        t.size,
        IntraDirectionalAngle::try_from_p_angle(p_angle)?,
        primary_edges,
        &mut primary,
        width,
    )?;
    let mut second = workspace.take_intra_prediction_buffer(
        IntraPredictionScratchBuffer::Secondary,
        PlaneId::Y,
        width * height,
    )?;
    predict_intra_directional_angle_rect_one_sided_idif_into_with(
        backend,
        t.bit_depth,
        t.size,
        IntraDirectionalAngle::try_from_p_angle(secondary.second_angle)?,
        second_edges,
        &mut second,
        width,
    )?;
    apply_ibp_dr_blend_rect_with(backend, t.size, p_angle, &mut primary, &second)?;
    workspace.recycle_intra_prediction_buffer(IntraPredictionScratchBuffer::Secondary, second);
    write_intra_prediction_block(backend, workspace, block, primary, t)
}

pub(crate) fn reconstruct_cardinal_mrl_luma_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    direction: IntraCardinalDirection,
    mrl: OneSidedMrl,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let prediction = build_mrl_luma_prediction(
        backend,
        workspace,
        t.size,
        mrl.secondary_mrl,
        |ws, secondary, prediction| {
            let (mrl_idx, above_idx) = if secondary {
                (0, 0)
            } else {
                (mrl.mrl_index, mrl.above_mrl_index)
            };
            cardinal_mrl_luma_prediction_into(
                ws,
                direction,
                (t.x, t.y),
                t.size,
                (mrl_idx, above_idx),
                availability,
                t.bit_depth,
                prediction,
            )
        },
    )?;
    write_intra_prediction_block(backend, workspace, block, prediction, t)
}

#[expect(clippy::too_many_arguments)]
pub(super) fn cardinal_mrl_luma_prediction_into<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    direction: IntraCardinalDirection,
    (x, y): (usize, usize),
    block_size: IntraRectBlockSize,
    (mrl_index, above_mrl_index): (usize, usize),
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
    prediction: &mut [T],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let mut edge = [T::default(); 64];
    let storage = workspace.plane(PlaneId::Y)?.storage_size();
    let (above_row, left_col) = (
        y.checked_sub(1 + above_mrl_index),
        x.checked_sub(1 + mrl_index),
    );
    let vertical = matches!(direction, IntraCardinalDirection::Vertical);
    let len = if vertical {
        block_size.width()
    } else {
        block_size.height()
    };
    let edge = &mut edge[..len];
    let row = || above_row.ok_or_else(invalid_directional_edge_state);
    let col = || left_col.ok_or_else(invalid_directional_edge_state);
    match (vertical, availability.above, availability.left) {
        (true, true, _) => gather_row_clamped(
            workspace,
            PlaneId::Y,
            (x, row()?),
            storage.width().saturating_sub(1),
            edge,
        )?,
        (false, _, true) => gather_column_clamped(
            workspace,
            PlaneId::Y,
            (col()?, y),
            storage.height().saturating_sub(1),
            edge,
        )?,
        (true, false, true) => edge.fill(workspace.reconstructed_sample(PlaneId::Y, col()?, y)?),
        (false, true, false) => edge.fill(workspace.reconstructed_sample(PlaneId::Y, x, row()?)?),
        (true, false, false) => edge.fill(noneighbour_above::<T>(bit_depth)),
        (false, false, false) => edge.fill(noneighbour_left::<T>(bit_depth)),
    }
    let edges = if vertical {
        IntraDirectionalAngleEdges::above(edge)
    } else {
        IntraDirectionalAngleEdges::left(edge)
    };
    splot_recon::predict_intra_cardinal_directional_rect_into(
        bit_depth,
        block_size,
        direction,
        edges,
        prediction,
        block_size.width(),
    )?;
    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn build_one_sided_idif_edge_for_side<T: ReconSample>(
    backend: SimdBackend,
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
    (x, y): (usize, usize),
    (width, height): (usize, usize),
    above: bool,
    num4_far: usize,
    (mrl_index, above_mrl_index): (usize, usize),
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
    edge_filter: OneSidedEdgeFilter,
) -> core::result::Result<OneSidedIdifEdge<T>, GeneralIntraResidualError> {
    let (has_primary, has_opposite) = if above {
        (availability.above, availability.left)
    } else {
        (availability.left, availability.above)
    };
    if !has_primary {
        let (corner_val, fill_val) = if !has_opposite {
            (
                noneighbour_corner::<T>(bit_depth),
                if above {
                    noneighbour_above::<T>(bit_depth)
                } else {
                    noneighbour_left::<T>(bit_depth)
                },
            )
        } else {
            let (fx, fy) = if above {
                (
                    x.checked_sub(mrl_index + 1)
                        .ok_or_else(invalid_directional_edge_state)?,
                    y,
                )
            } else {
                (
                    x,
                    y.checked_sub(1)
                        .and_then(|r| r.checked_sub(above_mrl_index))
                        .ok_or_else(invalid_directional_edge_state)?,
                )
            };
            let fallback = workspace.reconstructed_sample(plane_id, fx, fy)?;
            (fallback, fallback)
        };
        return build_one_sided_idif_edge(
            backend,
            width,
            height,
            mrl_index,
            edge_filter,
            || Ok(corner_val),
            |edge| {
                edge.fill(fill_val);
                Ok(())
            },
        );
    }
    let storage = workspace.plane(plane_id)?.storage_size();
    let (max_axis, start, primary_len) = if above {
        (
            storage
                .width()
                .checked_sub(1)
                .ok_or_else(invalid_directional_edge_state)?,
            x,
            width,
        )
    } else {
        (
            storage
                .height()
                .checked_sub(1)
                .ok_or_else(invalid_directional_edge_state)?,
            y,
            height,
        )
    };
    let limit = primary_len
        .checked_add(num4_far.saturating_mul(4))
        .and_then(|v| v.checked_sub(1))
        .and_then(|v| start.checked_add(v))
        .map_or(max_axis, |l| l.min(max_axis));
    if above {
        let above_row = y
            .checked_sub(1)
            .and_then(|r| r.checked_sub(above_mrl_index))
            .ok_or_else(invalid_directional_edge_state)?;
        let corner_col = if has_opposite {
            x.checked_sub(1).unwrap_or(x)
        } else {
            x
        };
        build_one_sided_idif_edge(
            backend,
            width,
            height,
            mrl_index,
            edge_filter,
            || workspace.reconstructed_sample(plane_id, corner_col, above_row),
            |edge| gather_row_clamped(workspace, plane_id, (x, above_row), limit, edge),
        )
    } else {
        let left_col = x
            .checked_sub(1)
            .and_then(|c| c.checked_sub(mrl_index))
            .ok_or_else(invalid_directional_edge_state)?;
        let corner_row = if has_opposite {
            y.checked_sub(1)
                .ok_or_else(invalid_directional_edge_state)?
        } else {
            y
        };
        build_one_sided_idif_edge(
            backend,
            width,
            height,
            mrl_index,
            edge_filter,
            || workspace.reconstructed_sample(plane_id, left_col, corner_row),
            |edge| gather_column_clamped(workspace, plane_id, (left_col, y), limit, edge),
        )
    }
}

fn build_one_sided_idif_edge<T: ReconSample>(
    backend: SimdBackend,
    width: usize,
    height: usize,
    mrl_index: usize,
    edge_filter: OneSidedEdgeFilter,
    corner: impl FnOnce() -> core::result::Result<T, ReconError>,
    in_edge: impl FnOnce(&mut [T]) -> core::result::Result<(), ReconError>,
) -> core::result::Result<OneSidedIdifEdge<T>, GeneralIntraResidualError> {
    let (max_base, edge_len) = width
        .checked_add(height)
        .and_then(|v| v.checked_sub(1))
        .and_then(|v| v.checked_add(mrl_index.checked_mul(2)?))
        .and_then(|max_base| Some((max_base, max_base.checked_add(5)?)))
        .ok_or_else(invalid_directional_edge_state)?;
    let mut edge = OneSidedIdifEdge::new(edge_len)?;
    edge.samples[1] = corner()?;
    in_edge(&mut edge.samples[2..max_base + 3])?;
    finalize_one_sided_idif_edge(
        backend,
        &mut edge.samples[..edge.len],
        max_base,
        edge_filter,
    )?;
    Ok(edge)
}

pub(super) fn finalize_one_sided_idif_edge<T: ReconSample>(
    backend: SimdBackend,
    edge: &mut [T],
    max_base: usize,
    filter: OneSidedEdgeFilter,
) -> core::result::Result<(), GeneralIntraResidualError> {
    if let Some(opposite) = filter.corner_opposite {
        let corner = edge
            .get(1)
            .ok_or_else(invalid_directional_edge_state)?
            .to_u16();
        let own0 = edge
            .get(2)
            .ok_or_else(invalid_directional_edge_state)?
            .to_u16();
        edge[1] = T::try_from_u16(filter_intra_edge_corner(opposite, corner, own0))?;
    }
    if filter.num_px > 0
        && let Some(window) = edge.get_mut(1..)
    {
        apply_intra_edge_filter_with(backend, window, filter.num_px, filter.strength)?;
    }
    edge[0] = edge[1];
    let last_in_edge = edge[max_base + 2];
    if let Some(slot) = edge.get_mut(max_base + 3) {
        *slot = last_in_edge;
    }
    if let Some(slot) = edge.get_mut(max_base + 4) {
        *slot = last_in_edge;
    }
    Ok(())
}

pub(super) fn gather_row_clamped<T: ReconSample>(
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

pub(super) fn gather_column_clamped<T: ReconSample>(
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
