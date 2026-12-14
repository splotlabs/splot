// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! DIP and Paeth intra entries with their edge helpers.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraBlockFrame, IntraDipEdges, IntraPaethEdges, PlaneId,
    ReconSample, predict_intra_dip_rect_into_with, predict_intra_paeth_rect_into_with,
};

use super::one_sided::{gather_column_clamped, gather_row_clamped};
use super::sink::{
    IntraEdgeAvailability, IntraTarget, add_residual_if_nonzero, invalid_directional_edge_state,
    noneighbour_above, noneighbour_corner, noneighbour_left, predict_intra_block,
};
use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError};

const MI_SIZE: usize = 4;
const MAX_DIP_EDGE_SAMPLES: usize = 80;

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
    } else if let Some(left_col) = left_col {
        above_slice.fill(workspace.reconstructed_sample(PlaneId::Y, left_col, y)?);
    } else {
        above_slice.fill(noneighbour_above::<T>(bit_depth));
    }
    let left_slice = left_buf
        .get_mut(..left_len)
        .ok_or_else(invalid_directional_edge_state)?;
    if availability.left {
        collect(false, left_slice)?;
    } else if let Some(above_row) = above_row {
        left_slice.fill(workspace.reconstructed_sample(PlaneId::Y, x, above_row)?);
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

pub(crate) fn synth_edge<'a, T: ReconSample>(
    primary: Option<&'a [T]>,
    fallback: Option<&[T]>,
    default_fill: T,
    len: usize,
    synth: &'a mut [T; 128],
) -> core::result::Result<&'a [T], GeneralIntraResidualError> {
    if let Some(edge) = primary {
        return edge
            .get(..len)
            .ok_or(GeneralIntraResidualError::InvalidDirectionalEdgeState);
    }
    let fill = fallback
        .and_then(|e| e.first().copied())
        .unwrap_or(default_fill);
    synth[..len.min(128)].fill(fill);
    synth
        .get(..len)
        .ok_or(GeneralIntraResidualError::InvalidDirectionalEdgeState)
}

pub(crate) fn reconstruct_paeth_block<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    t: IntraTarget,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (width, height) = (t.size.width(), t.size.height());
    let mut edges = splot_recon::CurrentFrameIntraEdges::default();
    workspace.intra_dc_edges_for_rect_into(t.plane_id, t.x, t.y, t.size, &mut edges)?;
    let above_samples = availability.above.then(|| edges.above_samples()).flatten();
    let left_samples = availability.left.then(|| edges.left_samples()).flatten();
    let (mut above_synth, mut left_synth) = ([T::default(); 128], [T::default(); 128]);
    let above = synth_edge(
        above_samples,
        left_samples,
        noneighbour_above(t.bit_depth),
        width,
        &mut above_synth,
    )?;
    let left = synth_edge(
        left_samples,
        above_samples,
        noneighbour_left(t.bit_depth),
        height,
        &mut left_synth,
    )?;
    let top_left = match (above_samples, left_samples) {
        (Some(_), Some(_)) => {
            let (Some(cx), Some(cy)) = (t.x.checked_sub(1), t.y.checked_sub(1)) else {
                return Err(GeneralIntraResidualError::InvalidDirectionalEdgeState);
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
mod tests {
    use super::*;
    use splot_recon::PixelFormat;

    #[test]
    fn available_dip_edge_matches_the_per_sample_reads() {
        let (width, height) = (24, 20);
        let mut ws = super::super::new_general_intra_workspace::<u16>(
            width,
            height,
            BitDepth::Ten,
            PixelFormat::Yuv420,
        )
        .unwrap();
        for row in 0..height {
            for col in 0..width {
                ws.set_reconstructed_sample(PlaneId::Y, col, row, (row * 40 + col) as u16)
                    .unwrap();
            }
        }
        for (x, y, w, h, ar, bl) in [
            (4, 3, 4, 4, 0, 0),
            (4, 3, 8, 4, 1, 0),
            (16, 3, 8, 4, 4, 0),
            (19, 3, 4, 4, 3, 0),
            (3, 16, 4, 4, 0, 3),
        ] {
            let mut above_buf = [u16::MAX; MAX_DIP_EDGE_SAMPLES];
            let mut left_buf = [u16::MAX; MAX_DIP_EDGE_SAMPLES];
            let (left, above, tl) = dip_reference_edges(
                &ws,
                (x, y),
                (w, h),
                (ar, bl),
                IntraEdgeAvailability::new(true, true),
                BitDepth::Ten,
                &mut above_buf,
                &mut left_buf,
            )
            .unwrap();
            assert_eq!(
                tl,
                ws.reconstructed_sample(PlaneId::Y, x - 1, y - 1).unwrap()
            );
            let above_len = w + (w >> 2);
            let above_rd = (w + ar * MI_SIZE).min(above_len);
            let mut exp_a: Vec<u16> = (x..(x + above_rd).min(width))
                .map(|c| ws.reconstructed_sample(PlaneId::Y, c, y - 1).unwrap())
                .collect();
            exp_a.resize(above_len, *exp_a.last().unwrap());
            assert_eq!(above, exp_a);
            let left_len = h + (h >> 2);
            let left_rd = (h + bl * MI_SIZE).min(left_len);
            let mut exp_l: Vec<u16> = (y..(y + left_rd).min(height))
                .map(|r| ws.reconstructed_sample(PlaneId::Y, x - 1, r).unwrap())
                .collect();
            exp_l.resize(left_len, *exp_l.last().unwrap());
            assert_eq!(left, exp_l);
        }
        let mut above_buf = [0u16; MAX_DIP_EDGE_SAMPLES];
        let mut left_buf = [0u16; MAX_DIP_EDGE_SAMPLES];
        assert!(
            dip_reference_edges(
                &ws,
                (width, 3),
                (4, 4),
                (0, 0),
                IntraEdgeAvailability::new(true, true),
                BitDepth::Ten,
                &mut above_buf,
                &mut left_buf,
            )
            .is_err()
        );
    }
}
