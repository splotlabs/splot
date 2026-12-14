// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Directional, MRL, IBP, cardinal, and chroma-mode intra reconstruction entries.

use core::ops::{Deref, DerefMut};

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDirectionalAngle,
    IntraDirectionalAngleEdges, IntraDirectionalAngleIdifEdges, IntraMiddleDirectionalAngle,
    IntraMiddleDirectionalAngleEdges, IntraMiddleDirectionalAngleIdifEdges,
    IntraMiddleDirectionalAngleIdifMrlEdges, IntraPredictionScratchBuffer, IntraRectBlockSize,
    IntraSmoothMode, PlaneId, ReconError, ReconSample, apply_ibp_dr_blend_rect_with,
    apply_intra_edge_filter_with, filter_intra_edge_corner,
    predict_intra_cardinal_directional_rect_into, predict_intra_directional_angle_rect_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_into_with,
    predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with,
    predict_intra_middle_directional_angle_rect_idif_into_with,
    predict_intra_middle_directional_angle_rect_idif_mrl_into_with,
    predict_intra_middle_directional_angle_rect_into_with,
};

use super::{
    IntraEdgeAvailability, IntraTarget, build_mrl_luma_prediction, fill_edge_from_neighbour,
    gather_column_clamped, gather_row_clamped, invalid_directional_edge_state, noneighbour_above,
    noneighbour_corner, noneighbour_left, predict_intra_block, reconstruct_dc_block,
    reconstruct_paeth_block, reconstruct_smooth_block, synth_edge, write_intra_prediction_block,
};
use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError, SupportedChromaMode};

const ONE_SIDED_IDIF_EDGE_CAPACITY: usize = 138;
const TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY: usize = 135;

pub(crate) struct IdifEdge<T: ReconSample, const N: usize> {
    samples: [T; N],
    len: usize,
}

pub(crate) type OneSidedIdifEdge<T> = IdifEdge<T, ONE_SIDED_IDIF_EDGE_CAPACITY>;
type TwoSidedMiddleIdifEdge<T> = IdifEdge<T, TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY>;
type MiddleEdge<T> = IdifEdge<T, 65>;

impl<T: ReconSample, const N: usize> IdifEdge<T, N> {
    pub(crate) fn new(len: usize) -> core::result::Result<Self, GeneralIntraResidualError> {
        if len > N {
            return Err(invalid_directional_edge_state());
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

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TwoSidedMiddleEdgeFilters {
    pub above: OneSidedEdgeFilter,
    pub left: OneSidedEdgeFilter,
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
        return Err(invalid_directional_edge_state());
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
        let prediction =
            build_mrl_luma_prediction(backend, workspace, t.size, true, |ws, sec, out| {
                let m = if sec { OneSidedMrl::default() } else { mrl };
                let idif = build_edge(ws, m, OneSidedEdgeFilter::default())?;
                predict_intra_directional_angle_rect_one_sided_idif_mrl_into_with(
                    backend,
                    t.bit_depth,
                    t.size,
                    angle,
                    idif_edges(above, &idif),
                    m.mrl_index,
                    out,
                    width,
                )?;
                Ok(())
            })?;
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
    let (above_idif, left_idif) = (
        build_side(true, above_far, above_filter)?,
        build_side(false, left_far, left_filter)?,
    );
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
        IntraCardinalDirection::Vertical => IntraDirectionalAngleEdges::above(synth_edge(
            above,
            left,
            noneighbour_above(t.bit_depth),
            t.size.width(),
            &mut synth,
        )?),
        IntraCardinalDirection::Horizontal => IntraDirectionalAngleEdges::left(synth_edge(
            left,
            above,
            noneighbour_left(t.bit_depth),
            t.size.height(),
            &mut synth,
        )?),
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
        |ws, sec, out| {
            let (mrl_idx, above_idx) = if sec {
                (0, 0)
            } else {
                (mrl.mrl_index, mrl.above_mrl_index)
            };
            let mut edge = [T::default(); 64];
            let storage = ws.plane(PlaneId::Y)?.storage_size();
            let vertical = matches!(direction, IntraCardinalDirection::Vertical);
            let edge = &mut edge[..if vertical {
                t.size.width()
            } else {
                t.size.height()
            }];
            let row = || {
                t.y.checked_sub(1 + above_idx)
                    .ok_or_else(invalid_directional_edge_state)
            };
            let col = || {
                t.x.checked_sub(1 + mrl_idx)
                    .ok_or_else(invalid_directional_edge_state)
            };
            match (vertical, availability.above, availability.left) {
                (true, true, _) => gather_row_clamped(
                    ws,
                    PlaneId::Y,
                    (t.x, row()?),
                    storage.width().saturating_sub(1),
                    edge,
                )?,
                (false, _, true) => gather_column_clamped(
                    ws,
                    PlaneId::Y,
                    (col()?, t.y),
                    storage.height().saturating_sub(1),
                    edge,
                )?,
                (true, false, true) => {
                    edge.fill(ws.reconstructed_sample(PlaneId::Y, col()?, t.y)?);
                }
                (false, true, false) => {
                    edge.fill(ws.reconstructed_sample(PlaneId::Y, t.x, row()?)?);
                }
                (true, false, false) => edge.fill(noneighbour_above::<T>(t.bit_depth)),
                (false, false, false) => edge.fill(noneighbour_left::<T>(t.bit_depth)),
            }
            let edges = if vertical {
                IntraDirectionalAngleEdges::above(edge)
            } else {
                IntraDirectionalAngleEdges::left(edge)
            };
            predict_intra_cardinal_directional_rect_into(
                t.bit_depth,
                t.size,
                direction,
                edges,
                out,
                t.size.width(),
            )?;
            Ok(())
        },
    )?;
    write_intra_prediction_block(backend, workspace, block, prediction, t)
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
            let fb = workspace.reconstructed_sample(plane_id, fx, fy)?;
            (fb, fb)
        };
        return build_one_sided_idif_edge(
            backend,
            width,
            height,
            mrl_index,
            edge_filter,
            || Ok(corner_val),
            |e| {
                e.fill(fill_val);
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
        let corner_col = if has_opposite { x.saturating_sub(1) } else { x };
        build_one_sided_idif_edge(
            backend,
            width,
            height,
            mrl_index,
            edge_filter,
            || workspace.reconstructed_sample(plane_id, corner_col, above_row),
            |e| gather_row_clamped(workspace, plane_id, (x, above_row), limit, e),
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
            |e| gather_column_clamped(workspace, plane_id, (left_col, y), limit, e),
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
        .and_then(|mb| Some((mb, mb.checked_add(5)?)))
        .ok_or_else(invalid_directional_edge_state)?;
    let mut edge = OneSidedIdifEdge::new(edge_len)?;
    edge.samples[1] = corner()?;
    in_edge(&mut edge.samples[2..max_base + 3])?;
    finalize_idif_edge(
        backend,
        &mut edge.samples[..edge.len],
        max_base,
        edge_filter,
    )?;
    Ok(edge)
}

fn finalize_idif_edge<T: ReconSample>(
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
    let last = edge[max_base + 2];
    if let Some(slot) = edge.get_mut(max_base + 3) {
        *slot = last;
    }
    if let Some(slot) = edge.get_mut(max_base + 4) {
        *slot = last;
    }
    Ok(())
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
            build_two_sided_middle_idif_edge(backend, width, filters.above, corner, |e| {
                gather_row_clamped(workspace, t.plane_id, (t.x, above_row), max_x, e)
            })?;
        let left_idif =
            build_two_sided_middle_idif_edge(backend, height, filters.left, corner, |e| {
                gather_column_clamped(workspace, t.plane_id, (left_col, t.y), max_y, e)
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
            return Err(invalid_directional_edge_state());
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
        |ws, sec, out| {
            let (mrl_idx, above_idx, sb_edge) = if sec {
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
                out,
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
    let storage = workspace.plane(PlaneId::Y)?.storage_size();
    let max_x = storage
        .width()
        .checked_sub(1)
        .ok_or_else(invalid_directional_edge_state)?;
    let max_y = storage
        .height()
        .checked_sub(1)
        .ok_or_else(invalid_directional_edge_state)?;
    let above_row = || {
        y.checked_sub(1 + above_mrl_index)
            .ok_or_else(invalid_directional_edge_state)
    };
    let left_col = || {
        x.checked_sub(1 + mrl_index)
            .ok_or_else(invalid_directional_edge_state)
    };
    let (above_idif, left_idif) = match (availability.above, availability.left) {
        (true, have_left) => {
            let ar = above_row()?;
            let lim_x = x.saturating_add(width.saturating_sub(1)).min(max_x);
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
                        lim_x,
                        pos,
                    )?)
                },
            )?;
            let left = if have_left {
                let lc = left_col()?;
                let lim_y = y.saturating_add(height.saturating_sub(1)).min(max_y);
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
                            lim_y,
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
            let lim_y = y.saturating_add(height.saturating_sub(1)).min(max_y);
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
                            lim_y,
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
    in_edge: impl FnOnce(&mut [T]) -> core::result::Result<(), ReconError>,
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
    finalize_idif_edge(backend, &mut edge, max_base, edge_filter)?;
    Ok(edge)
}

fn build_directional_middle_rect_edges<T: ReconSample>(
    left_neighbour: Option<&[T]>,
    above_neighbour: Option<&[T]>,
    availability: IntraEdgeAvailability,
    width: usize,
    height: usize,
    bit_depth: BitDepth,
) -> core::result::Result<(MiddleEdge<T>, MiddleEdge<T>), GeneralIntraResidualError> {
    let (mut left, mut above) = (MiddleEdge::new(height + 1)?, MiddleEdge::new(width + 1)?);
    let (fill_above, fill_left) = (
        noneighbour_above::<T>(bit_depth),
        noneighbour_left::<T>(bit_depth),
    );
    let (left_samples, above_samples) = (
        left_neighbour.unwrap_or(&[]),
        above_neighbour.unwrap_or(&[]),
    );
    match (availability.left, availability.above) {
        (true, true) => return Err(invalid_directional_edge_state()),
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
        .unwrap_or_else(|| noneighbour_corner::<T>(bit_depth));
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

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_chroma_block_into<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    target: IntraTarget,
    mode: SupportedChromaMode,
    (num4_above_right, num4_below_left): (usize, usize),
    ibp_dc: bool,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let base_target = target.with_dpcm(None);
    match mode {
        SupportedChromaMode::Dc => {
            reconstruct_dc_block(backend, workspace, block, base_target, ibp_dc, availability)
        }
        SupportedChromaMode::Smooth
        | SupportedChromaMode::SmoothVertical
        | SupportedChromaMode::SmoothHorizontal => reconstruct_smooth_block(
            backend,
            workspace,
            block,
            base_target,
            match mode {
                SupportedChromaMode::SmoothVertical => IntraSmoothMode::SmoothVertical,
                SupportedChromaMode::SmoothHorizontal => IntraSmoothMode::SmoothHorizontal,
                _ => IntraSmoothMode::Smooth,
            },
            (num4_above_right, num4_below_left),
            availability,
        ),
        SupportedChromaMode::Paeth => {
            reconstruct_paeth_block(backend, workspace, block, base_target, availability)
        }
        SupportedChromaMode::D135Follow
        | SupportedChromaMode::D135
        | SupportedChromaMode::D113Follow
        | SupportedChromaMode::D113
        | SupportedChromaMode::D157Follow
        | SupportedChromaMode::D157 => {
            let side = target.size.log2_width();
            let square = IntraTarget {
                size: IntraRectBlockSize::new(side, side)?,
                ..base_target
            };
            let p_angle = match mode {
                SupportedChromaMode::D113Follow | SupportedChromaMode::D113 => 113,
                SupportedChromaMode::D157Follow | SupportedChromaMode::D157 => 157,
                _ => 135,
            };
            reconstruct_middle_block(
                backend,
                workspace,
                block,
                square,
                p_angle,
                availability,
                TwoSidedMiddleEdgeFilters::default(),
            )
        }
        SupportedChromaMode::VerticalFollow
        | SupportedChromaMode::Vertical
        | SupportedChromaMode::HorizontalFollow
        | SupportedChromaMode::Horizontal => reconstruct_cardinal_block(
            backend,
            workspace,
            block,
            target,
            if matches!(
                mode,
                SupportedChromaMode::VerticalFollow | SupportedChromaMode::Vertical
            ) {
                IntraCardinalDirection::Vertical
            } else {
                IntraCardinalDirection::Horizontal
            },
            availability,
        ),
        SupportedChromaMode::D45Follow
        | SupportedChromaMode::D45
        | SupportedChromaMode::D67Follow
        | SupportedChromaMode::D67
        | SupportedChromaMode::D203Follow
        | SupportedChromaMode::D203 => {
            let (p_angle, from_above, extend, avail) = match mode {
                SupportedChromaMode::D45Follow | SupportedChromaMode::D45 => {
                    (45, true, num4_above_right, availability)
                }
                SupportedChromaMode::D67Follow | SupportedChromaMode::D67 => {
                    (67, true, num4_above_right, availability)
                }
                _ => (
                    203,
                    false,
                    num4_below_left,
                    IntraEdgeAvailability::new(false, availability.left),
                ),
            };
            reconstruct_one_sided_block(
                backend,
                workspace,
                block,
                target,
                p_angle,
                from_above,
                extend,
                OneSidedMrl::default(),
                avail,
                OneSidedEdgeFilter::default(),
            )
        }
    }
}
