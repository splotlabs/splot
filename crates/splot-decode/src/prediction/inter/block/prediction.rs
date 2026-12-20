// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::pipeline::reconstruct::IntraEdgeAvailability;
use splot_recon::CurrentFrameSurface;

inter_fns! {
    pub(super) fn sub8x8_chroma_disables_compound(luma_size: BlockSize, chroma_size: BlockSize) -> bool => {
        let (w, h) = (luma_size.width_samples(), luma_size.height_samples());
        luma_size.index() != chroma_size.index() || (w.min(h) == 4 && w.max(h) >= 16)
    };

    /// `block` placed at its leaf in a tile that starts at 4x4 position `(row, col)`.
    #[inline]
    pub fn placed_inter_block_at(frontier: &DecodeBlockFrontier, start: (usize, usize), (w, h): (usize, usize), chroma_planes: bool, block: InterBlock) -> PlacedInterBlock =>
        InterPlacement::new(frontier, start, chroma_planes).place((frontier.r, frontier.c, w, h), block);
}

inter_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct InterPlacement {
        chroma_mi_origin: [u16; 2], chroma_mi_size: [u8; 2], sub8x8_chroma: Option<bool>,
        interintra_chroma: bool, interintra_edges: [IntraEdgeAvailability; 2],
    }
}

impl InterPlacement {
    inter_fns! {
        pub(super) fn new(f: &DecodeBlockFrontier, (r, c): (usize, usize), chroma_planes: bool) -> Self => {
            let cr = f.chroma_ref_geometry();
            let (col, row, size) = if f.has_chroma { (cr.col(), cr.row(), cr.size()) } else { (f.c, f.r, f.b_size) };
            let predict_chroma = chroma_planes && !f.is_luma_part();
            let mixed_offset = !f.is_luma_part() && !f.is_chroma_part() && f.is_mixed_region() && f.chroma_offset;
            Self {
                chroma_mi_origin: [col as u16, row as u16], chroma_mi_size: [size.num_4x4_wide() as u8, size.num_4x4_high() as u8],
                sub8x8_chroma: predict_chroma.then(|| sub8x8_chroma_disables_compound(f.b_size, cr.size())),
                interintra_chroma: f.has_chroma && !mixed_offset,
                interintra_edges: [IntraEdgeAvailability::new(f.r > r, f.c > c), IntraEdgeAvailability::new(f.has_chroma && cr.row() > r, f.has_chroma && cr.col() > c)],
            }
        };
        pub(super) fn luma((row, col, w, h): (usize, usize, usize, usize)) -> [u32; 4] => [col, row, w, h].map(|v| (v * 4) as u32);
        pub(super) fn predict_chroma(self) -> bool => self.sub8x8_chroma.is_some();
        #[cfg_attr(not(debug_assertions), inline(always))] pub(super) fn place_geom(self, rect: (usize, usize, usize, usize)) -> PlacedInterGeometry => {
            let chroma_luma = [self.chroma_mi_origin[0], self.chroma_mi_origin[1], u16::from(self.chroma_mi_size[0]), u16::from(self.chroma_mi_size[1])].map(|v| u32::from(v) * 4);
            PlacedInterGeometry { luma: Self::luma(rect), chroma_luma, predict_chroma: self.predict_chroma(), sub8x8_chroma: self.sub8x8_chroma == Some(true), interintra_chroma: self.interintra_chroma, interintra_edges: self.interintra_edges }
        };
        #[cfg_attr(not(debug_assertions), inline(always))] pub(super) fn place(self, rect: (usize, usize, usize, usize), block: InterBlock) -> PlacedInterBlock => { let g = self.place_geom(rect); PlacedInterBlock { luma: g.luma, chroma_luma: g.chroma_luma, predict_chroma: g.predict_chroma, sub8x8_chroma: g.sub8x8_chroma, interintra_chroma: g.interintra_chroma, interintra_edges: g.interintra_edges, block } };
    }
}

inter_fns! {
    #[expect(clippy::too_many_arguments)] pub fn reconstruct_placed_inter_block[T: ReconSample](backend: splot_core::simd::SimdBackend, interintra_scratch: &mut super::interintra::InterIntraScratch<T>, workspace: &mut CurrentFrameWorkspace<T>, placed: &PlacedInterBlock, block_decoded: &TileBlockDecodedState, lists: super::super::BlockLists<'_, T>, reference: &InterReferenceState<T>, bit_depth: BitDepth, enable_ibp: bool, tile_offset: ByteOffset) -> Result<()> => reconstruct_placed_inter_ref(backend, interintra_scratch, workspace, placed.as_ref(), block_decoded, lists, reference, bit_depth, enable_ibp, tile_offset, &mut super::super::mc::McScratch::default());

    #[cold] #[inline(never)] #[expect(clippy::too_many_arguments)]
    pub(super) fn reconstruct_placed_inter_ref[T: ReconSample](
        backend: splot_core::simd::SimdBackend, interintra_scratch: &mut super::interintra::InterIntraScratch<T>,
        workspace: &mut CurrentFrameWorkspace<T>, placed: PlacedInterRef<'_>, block_decoded: &TileBlockDecodedState,
        lists: super::super::BlockLists<'_, T>, reference: &InterReferenceState<T>, bit_depth: BitDepth,
        enable_ibp: bool, tile_offset: ByteOffset, mc: &mut super::super::mc::McScratch,
    ) -> Result<()> => {
        if let Some(prediction) = placed.block.interintra {
            super::predict_interintra_planes(backend, interintra_scratch, workspace, placed.geom, block_decoded, prediction.mode(), enable_ibp, bit_depth)?;
        }
        let held = super::super::hold_inter_block_references(lists, reference, placed)?;
        held.predict_into(backend, &mut CurrentFrameSurface::Frame(workspace), placed, tile_offset, mc)?;
        if placed.block.bawp.enabled {
            super::super::bawp::apply_bawp(backend, workspace, held.reference0_samples(), placed.geom, placed.block.bawp, placed.block.mv, tile_offset)?;
        }
        if let Some(interintra) = placed.block.interintra {
            for (p, samples) in interintra_scratch.planes() {
                match interintra {
                    InterIntraPrediction::SmoothMask { mode } => workspace.blend_smooth_interintra_rect_with(backend, p.plane, p.x, p.y, p.size, mode, samples),
                    InterIntraPrediction::WedgeMask { wedge_index, .. } => workspace.blend_wedge_interintra_rect_with(backend, p.plane, p.x, p.y, p.size, placed.geom.luma_w(), placed.geom.luma_h(), usize::from(wedge_index), p.sub_x, p.sub_y, samples),
                }?;
            }
        }
        Ok(())
    };

    pub fn reconstruct_pure_inter_block_u16(backend: splot_core::simd::SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, u16>, placed: &PlacedInterBlock, lists: super::super::BlockLists<'_, u16>, reference: &InterReferenceState<u16>) -> Result<()> => reconstruct_pure_inter_block(backend, sink, placed.as_ref(), lists, reference, ByteOffset::new(0), &mut super::super::mc::McScratch::default());
    #[inline]
    pub(super) fn reconstruct_pure_inter_block[T: ReconSample](
        backend: splot_core::simd::SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, placed: PlacedInterRef<'_>,
        lists: super::super::BlockLists<'_, T>, reference: &InterReferenceState<T>, tile_offset: ByteOffset, mc: &mut super::super::mc::McScratch,
    ) -> Result<()> => {
        let held = super::super::hold_inter_block_references(lists, reference, placed)?;
        held.predict_into(backend, sink, placed, tile_offset, mc)?;
        #[cfg(feature = "block-evidence")]
        crate::block_evidence::stages::prediction(|selection| {
            observe_translation(selection, held.reference0_samples(), sink.info().pixel_format(), placed, lists.0, tile_offset);
        });
        Ok(())
    };

    #[cfg(feature = "block-evidence")]
    fn observe_translation[T: ReconSample](
        selection: crate::block_evidence::Selection<'_>, samples: super::super::reference::ReferenceSamples<'_, T>,
        format: splot_recon::PixelFormat, placed: PlacedInterRef<'_>, slots: &[u32], offset: ByteOffset,
    ) => {
        use crate::block_evidence::{BlockReference, PredictionOperand, PredictionOperation};
        let plane = selection.plane;
        if placed.block.ref_frame1.is_some() || placed.block.warp_params[0].is_some() || placed.block.bawp.enabled
            || placed.block.interintra.is_some() || (plane != ReconPlaneId::Y && !placed.geom.predict_chroma) || samples.scaling(plane).is_scaled()
        { return; }
        let Ok(list_index) = u8::try_from(placed.block.ref_frame0) else { return; };
        let Some(&slot) = slots.get(usize::from(list_index)) else { return; };
        let Some((_, sub_x, sub_y)) = mc::mc_planes(format).into_iter().find(|&(id, ..)| id == plane) else { return; };
        let Some(put) = mc::unscaled_put(placed.geom.motion_compensation_rect(), plane, (sub_x, sub_y), placed.block.mv, samples) else { return; };
        if !selection.inside(put.rect) { return; }
        let Some(filter) = put.horizontal_filter(placed.block.interp) else { return; };
        let x = filter.origin[0] + (selection.point.x() - put.rect.x()) as i32;
        let y = (filter.origin[1] + (selection.point.y() - put.rect.y()) as i32).clamp(0, put.last[1]);
        let Ok(view) = samples.plane_view(plane, y, offset) else { return; };
        let Some(row) = view.readable_row(y as usize).and_then(|r| r.get(..=put.last[0] as usize)) else { return; };
        selection.record(
            put.rect,
            PredictionOperation::Horizontal {
                reference: BlockReference::Frame { list_index, slot, scaled: Some(false) },
                vector: placed.block.mv, interpolation: placed.block.interp, filter,
            },
            (0..filter.weights.len()).map(|i| {
                let x = (x + i as i32).clamp(0, put.last[0]) as usize;
                PredictionOperand { x, y: y as usize, value: row[x].to_u16() }
            }),
        );
    };

    pub fn predict_refined_inter_block_u16(backend: splot_core::simd::SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, u16>, units: &mut mc::RefinedUnits, placed: &PlacedInterBlock, refinemv: (bool, bool), refs: (super::super::BlockLists<'_, u16>, &InterReferenceState<u16>), predict: bool) -> Result<()> => predict_refined_inter_block(backend, sink, units, placed.as_ref(), refinemv, refs, predict, ByteOffset::new(0), |_| Ok(()));
    #[expect(clippy::too_many_arguments)]
    pub(super) fn predict_refined_inter_block[T: ReconSample](
        backend: splot_core::simd::SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, units: &mut mc::RefinedUnits,
        placed: PlacedInterRef<'_>, (use_refinemv, refinemv_switchable): (bool, bool),
        (lists, reference): (super::super::BlockLists<'_, T>, &InterReferenceState<T>),
        predict: bool, tile_offset: ByteOffset, records: impl FnOnce(&mc::RefinedUnits) -> Result<()>,
    ) -> Result<()> => {
        let held = super::super::hold_inter_block_references(lists, reference, placed)?;
        let block = held.compound_block(placed).ok_or(crate::DecodeHeaderStateError::InvalidInterBlockModeState)?
            .with_refinemv(use_refinemv).with_switchable_refinemv(refinemv_switchable);
        mc::refine_block_units(backend, sink, &block, units, tile_offset)?;
        records(units)?;
        if predict { mc::predict_refined_block(backend, sink, &block, units, tile_offset)?; }
        Ok(())
    };

    #[cfg(feature = "block-evidence")]
    pub(super) fn capture_inter_prediction[T: ReconSample](sink: &CurrentFrameSurface<'_, '_, T>, placed: PlacedInterRef<'_>) => {
        use crate::block_evidence::stages;
        let Some(plane) = stages::selected_plane() else { return; };
        let (format, chroma) = (sink.info().pixel_format(), plane != ReconPlaneId::Y);
        if chroma && !placed.geom.predict_chroma { return; }
        let (x, y, w, h) = placed.geom.motion_compensation_rect().plane_rect(
            plane, u32::from(u8::from(chroma) * format.subsampling_x()), u32::from(u8::from(chroma) * format.subsampling_y()),
        );
        if let Ok(rect) = splot_recon::PlaneRect::new(x, y, w, h) {
            stages::surface_prediction(sink, plane, rect);
            if placed.block.residual.is_none() { stages::skip_residual(plane, Some(rect)); }
        }
    };
}
