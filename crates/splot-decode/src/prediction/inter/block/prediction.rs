// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::pipeline::reconstruct::IntraEdgeAvailability;
use splot_recon::CurrentFrameSurface;

pub(super) fn sub8x8_chroma_disables_compound(
    luma_size: BlockSize,
    chroma_size: BlockSize,
) -> bool {
    luma_size.index() != chroma_size.index() || is_thin_4xn_nx4_block(luma_size)
}

fn is_thin_4xn_nx4_block(size: BlockSize) -> bool {
    let (width, height) = (size.width_samples(), size.height_samples());
    width.min(height) == 4 && width.max(height) >= 16
}

/// `block` placed at its leaf in a tile that starts at 4x4 position `(row, col)`.
#[inline]
pub fn placed_inter_block_at<B>(
    frontier: &DecodeBlockFrontier,
    (tile_row_start, tile_col_start): (usize, usize),
    (n4w, n4h): (usize, usize),
    chroma_planes: bool,
    block: B,
) -> PlacedInterBlock<B> {
    let luma_x = frontier.c * 4;
    let luma_y = frontier.r * 4;
    let luma_w = n4w * 4;
    let luma_h = n4h * 4;
    let chroma_ref = frontier.chroma_ref_geometry();
    let (chroma_luma_x, chroma_luma_y, chroma_luma_w, chroma_luma_h) = if frontier.has_chroma {
        let chroma_size = chroma_ref.size();
        (
            chroma_ref.col() * 4,
            chroma_ref.row() * 4,
            chroma_size.width_samples(),
            chroma_size.height_samples(),
        )
    } else {
        (luma_x, luma_y, luma_w, luma_h)
    };
    let mixed_offset_chroma = !frontier.is_luma_part()
        && !frontier.is_chroma_part()
        && frontier.is_mixed_region()
        && frontier.chroma_offset;
    let predict_chroma = chroma_planes && !frontier.is_luma_part();
    let interintra_edges = [
        IntraEdgeAvailability::new(frontier.r > tile_row_start, frontier.c > tile_col_start),
        IntraEdgeAvailability::new(
            frontier.has_chroma && chroma_ref.row() > tile_row_start,
            frontier.has_chroma && chroma_ref.col() > tile_col_start,
        ),
    ];
    PlacedInterBlock {
        luma: [luma_x, luma_y, luma_w, luma_h].map(|v| v as u32),
        chroma_luma: [chroma_luma_x, chroma_luma_y, chroma_luma_w, chroma_luma_h].map(|v| v as u32),
        predict_chroma,
        sub8x8_chroma: predict_chroma
            && sub8x8_chroma_disables_compound(frontier.b_size, chroma_ref.size()),
        interintra_chroma: frontier.has_chroma && !mixed_offset_chroma,
        interintra_edges,
        block,
    }
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
pub(super) fn reconstruct_placed_inter_block<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    interintra_scratch: &mut super::interintra::InterIntraScratch<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
    placed: &PlacedInterBlock,
    block_decoded: &TileBlockDecodedState,
    lists: super::super::BlockLists<'_, T>,
    reference: &InterReferenceState<T>,
    bit_depth: BitDepth,
    enable_ibp: bool,
    tile_offset: ByteOffset,
) -> Result<()> {
    let rect = placed.motion_compensation_rect();
    if let Some(prediction) = placed.block.interintra {
        super::predict_interintra_planes(
            backend,
            interintra_scratch,
            workspace,
            placed,
            block_decoded,
            prediction.mode(),
            enable_ibp,
            bit_depth,
        )?;
    }
    let held = super::super::hold_inter_block_references(lists, reference, placed)?;
    held.predict_into(
        backend,
        &mut CurrentFrameSurface::Frame(workspace),
        placed,
        rect,
        tile_offset,
    )?;
    if placed.block.bawp.enabled {
        super::super::bawp::apply_bawp(
            backend,
            workspace,
            held.reference0_samples(),
            placed,
            placed.block.bawp,
            placed.block.mv,
            tile_offset,
        )?;
    }
    if let Some(interintra) = placed.block.interintra {
        for (prediction, samples) in interintra_scratch.planes() {
            let blend = match interintra {
                InterIntraPrediction::SmoothMask { mode } => workspace
                    .blend_smooth_interintra_rect_with(
                        backend,
                        prediction.plane,
                        prediction.x,
                        prediction.y,
                        prediction.size,
                        mode,
                        samples,
                    ),
                InterIntraPrediction::WedgeMask { wedge_index, .. } => workspace
                    .blend_wedge_interintra_rect_with(
                        backend,
                        prediction.plane,
                        prediction.x,
                        prediction.y,
                        prediction.size,
                        placed.luma_w(),
                        placed.luma_h(),
                        usize::from(wedge_index),
                        prediction.sub_x,
                        prediction.sub_y,
                        samples,
                    ),
            };
            blend?;
        }
    }
    Ok(())
}

#[inline]
pub(super) fn reconstruct_pure_inter_block<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    placed: &PlacedInterBlock,
    lists: super::super::BlockLists<'_, T>,
    reference: &InterReferenceState<T>,
    tile_offset: ByteOffset,
) -> Result<()> {
    let held = super::super::hold_inter_block_references(lists, reference, placed)?;
    held.predict_into(
        backend,
        sink,
        placed,
        placed.motion_compensation_rect(),
        tile_offset,
    )?;
    #[cfg(feature = "block-evidence")]
    crate::block_evidence::stages::prediction(|selection| {
        observe_translation(
            selection,
            held.reference0_samples(),
            placed,
            lists.0,
            tile_offset,
        );
    });
    Ok(())
}

#[cfg(feature = "block-evidence")]
fn observe_translation<T: ReconSample>(
    selection: crate::block_evidence::Selection<'_>,
    samples: super::super::reference::ReferenceSamples<'_, T>,
    placed: &PlacedInterBlock,
    slots: &[u32],
    offset: ByteOffset,
) {
    use crate::block_evidence::{BlockReference, PredictionOperand, PredictionOperation};
    let plane = selection.plane;
    if placed.block.ref_frame1.is_some()
        || placed.block.warp_params[0].is_some()
        || placed.block.bawp.enabled
        || placed.block.interintra.is_some()
        || (plane != ReconPlaneId::Y && !placed.predict_chroma)
        || samples.scaling(plane).is_scaled()
    {
        return;
    }
    let Ok(list_index) = u8::try_from(placed.block.ref_frame0) else {
        return;
    };
    let Some(&slot) = slots.get(usize::from(list_index)) else {
        return;
    };
    let Some((_, sub_x, sub_y)) = mc::mc_planes(samples.info().pixel_format())
        .into_iter()
        .find(|&(id, ..)| id == plane)
    else {
        return;
    };
    let Some(put) = mc::unscaled_put(
        placed.motion_compensation_rect(),
        plane,
        (sub_x, sub_y),
        placed.block.mv,
        samples,
    ) else {
        return;
    };
    if !selection.inside(put.rect) {
        return;
    }
    let Some(filter) = put.horizontal_filter(placed.block.interp) else {
        return;
    };
    let x = filter.origin[0] + (selection.point.x() - put.rect.x()) as i32;
    let y = (filter.origin[1] + (selection.point.y() - put.rect.y()) as i32).clamp(0, put.last[1]);
    let Ok(view) = samples.plane_view(plane, y, offset) else {
        return;
    };
    let Some(row) = view.readable_row(y as usize) else {
        return;
    };
    let Some(row) = row.get(..=put.last[0] as usize) else {
        return;
    };
    selection.record(
        put.rect,
        PredictionOperation::Horizontal {
            reference: BlockReference::Frame {
                list_index,
                slot,
                scaled: Some(false),
            },
            vector: placed.block.mv,
            interpolation: placed.block.interp,
            filter,
        },
        (0..filter.weights.len()).map(|i| {
            let x = (x + i as i32).clamp(0, put.last[0]) as usize;
            PredictionOperand {
                x,
                y: y as usize,
                value: row[x].to_u16(),
            }
        }),
    );
}

#[expect(clippy::too_many_arguments)]
pub(super) fn predict_refined_inter_block<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    units: &mut mc::RefinedUnits,
    placed: &PlacedInterBlock,
    (use_refinemv, refinemv_switchable): (bool, bool),
    (lists, reference): (super::super::BlockLists<'_, T>, &InterReferenceState<T>),
    predict: bool,
    tile_offset: ByteOffset,
    records: impl FnOnce(&mc::RefinedUnits) -> Result<()>,
) -> Result<()> {
    let held = super::super::hold_inter_block_references(lists, reference, placed)?;
    let block = held
        .block_params(placed, placed.motion_compensation_rect())
        .with_refinemv(use_refinemv)
        .with_switchable_refinemv(refinemv_switchable)
        .into_compound()
        .ok_or(crate::DecodeHeaderStateError::InvalidInterBlockModeState)?;
    mc::refine_block_units(backend, sink, &block, units, tile_offset)?;
    records(units)?;
    if predict {
        mc::predict_refined_block(backend, sink, &block, units, tile_offset)?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub fn reconstruct_placed_inter_block_u16(
    backend: splot_core::simd::SimdBackend,
    interintra_scratch: &mut super::interintra::InterIntraScratch<u16>,
    workspace: &mut CurrentFrameWorkspace<u16>,
    placed: &PlacedInterBlock,
    block_decoded: &TileBlockDecodedState,
    lists: super::super::BlockLists<'_, u16>,
    reference: &InterReferenceState<u16>,
    bit_depth: BitDepth,
    enable_ibp: bool,
    tile_offset: ByteOffset,
) -> Result<()> {
    reconstruct_placed_inter_block(
        backend,
        interintra_scratch,
        workspace,
        placed,
        block_decoded,
        lists,
        reference,
        bit_depth,
        enable_ibp,
        tile_offset,
    )
}

pub fn reconstruct_pure_inter_block_u16(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, u16>,
    placed: &PlacedInterBlock,
    lists: super::super::BlockLists<'_, u16>,
    reference: &InterReferenceState<u16>,
    tile_offset: ByteOffset,
) -> Result<()> {
    reconstruct_pure_inter_block(backend, sink, placed, lists, reference, tile_offset)
}

#[expect(clippy::too_many_arguments)]
pub fn predict_refined_inter_block_u16(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, u16>,
    units: &mut mc::RefinedUnits,
    placed: &PlacedInterBlock,
    refine: (bool, bool),
    refs: (super::super::BlockLists<'_, u16>, &InterReferenceState<u16>),
    predict: bool,
    tile_offset: ByteOffset,
    records: &mut dyn FnMut(&mc::RefinedUnits) -> Result<()>,
) -> Result<()> {
    predict_refined_inter_block(
        backend,
        sink,
        units,
        placed,
        refine,
        refs,
        predict,
        tile_offset,
        records,
    )
}

#[expect(clippy::too_many_arguments)]
pub fn reconstruct_tip_output_u16(
    backend: splot_core::simd::SimdBackend,
    scratch: &mut super::super::InterDecodeScratch<u16>,
    planes: splot_recon::FramePlaneSamples<u16>,
    core: &FrameHeaderCore,
    sequence: &SequenceHeader,
    reference: &InterReferenceState<u16>,
    geometry: super::super::FrameDecodeGeometry,
    offset: ByteOffset,
) -> Result<(
    splot_recon::DecodedFrame<u16>,
    super::super::TemporalMotionField,
)> {
    super::super::reconstruct_tip_output(
        backend, scratch, planes, core, sequence, reference, geometry, offset,
    )
}

pub fn hold_reference_slot_u16(
    reference: &InterReferenceState<u16>,
    slot: u32,
) -> Result<super::super::reference::HeldFrameSamples<'_, u16>> {
    super::super::hold_reference_slot(reference, slot)
}

#[expect(clippy::too_many_arguments)]
pub fn add_inter_residual_to_workspace_u16(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, u16>,
    residual: &InterResidual,
    residual_blocks: &[InterResidualBlock],
    residual_coeffs: &[i32],
    qindex: u32,
    luma_use_tcq: bool,
    use_ddt: bool,
    bit_depth: BitDepth,
) -> Result<()> {
    super::super::add_inter_residual_to_workspace(
        backend,
        sink,
        residual,
        residual_blocks,
        residual_coeffs,
        qindex,
        luma_use_tcq,
        use_ddt,
        bit_depth,
    )
}

#[cfg(feature = "block-evidence")]
pub(super) fn capture_inter_prediction<T: ReconSample>(
    sink: &CurrentFrameSurface<'_, '_, T>,
    placed: &PlacedInterBlock,
) {
    use crate::block_evidence::stages;
    let Some(plane) = stages::selected_plane() else {
        return;
    };
    let format = sink.info().pixel_format();
    let chroma = plane != ReconPlaneId::Y;
    if chroma && !placed.predict_chroma {
        return;
    }
    let (x, y, width, height) = placed.motion_compensation_rect().plane_rect(
        plane,
        u32::from(u8::from(chroma) * format.subsampling_x()),
        u32::from(u8::from(chroma) * format.subsampling_y()),
    );
    if let Ok(rect) = splot_recon::PlaneRect::new(x, y, width, height) {
        stages::surface_prediction(sink, plane, rect);
        if placed.block.residual.is_none() {
            stages::skip_residual(plane, Some(rect));
        }
    }
}
