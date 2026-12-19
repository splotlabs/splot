// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reconstruction chunks: runs of one superblock's entries that tile a rectangle and precompute independently.

use super::*;
use crate::prediction::inter::block::deferred_recon::clipped_rect_is_inside_band;
use crate::prediction::inter::block::row_gate::{RowReferenceBounds, RowReferenceGate};

const RECON_CHUNK_AREA: usize = 128 * 128;

const EMPTY: [usize; 4] = [usize::MAX, usize::MAX, 0, 0];

inter_structs! {
    /// A run of superblock entries whose luma blocks tile `rect`; `bounds` covers every inter entry of the run.
    #[derive(Clone, Debug)]
    pub(super) struct ReconChunk {
        pub(super) entries: Range<usize>, pub(super) rect: Option<splot_recon::PlaneRect>,
        pub(super) bounds: RowReferenceBounds, pub(super) inter: bool, pub(super) writes: bool, extent: [usize; 4], area: usize,
    }
    /// One worker's results for a chunk, merged into the frame by the ordered commit.
    #[derive(Default)]
    pub(super) struct ChunkOutput[T: ReconSample] {
        pub(super) surface: Option<splot_recon::OwnedFrameRect<T>>, pub(super) temporal: Vec<TemporalMotionBlock>, pub(super) spans: Vec<[usize; 3]>,
        pub(super) error: Option<(usize, crate::DecodeError)>, pub(super) ran: bool,
    }
    #[derive(Clone, Copy)]
    struct InterShape { luma: [usize; 4], chroma: [usize; 4], predict_chroma: bool, reads_frame: bool }
}

inter_fns! {
    pub(super) fn chunk_slots(sb_h4: usize) -> usize => sb_h4.saturating_mul(4).pow(2).div_ceil(RECON_CHUNK_AREA).max(1);
    /// Cuts `range` into at most `slots` runs that each tile their luma bounding box, then marks the entries a chunk writes in `prepass`.
    /// `inter(i, bounds)` describes inter entry `i` and adds its reference reach to its chunk's `bounds`.
    fn plan_chunks(
        range: Range<usize>, luma: impl Fn(usize) -> Option<[usize; 4]>, mut inter: impl FnMut(usize, &mut RowReferenceBounds) -> Option<InterShape>,
        slots: usize, clip: [usize; 2], prepass: &mut [bool], chunks: &mut Vec<ReconChunk>,
    ) -> Result<()> => {
        chunks.clear();
        let open = |start: usize| ReconChunk { entries: start..start, rect: None, bounds: RowReferenceBounds::default(), inter: false, writes: false, extent: EMPTY, area: 0 };
        let mut last = open(range.start);
        for i in range.clone() {
            last.entries.end = i + 1;
            if let Some(r) = luma(i) {
                last.area += (r[2] - r[0]) * (r[3] - r[1]);
                last.extent = union(last.extent, r);
            }
            if chunks.len() + 1 < slots && i + 1 < range.end && last.area >= RECON_CHUNK_AREA && tiles(last.extent, last.area) && on_motion_grid(last.extent, clip) {
                chunks.try_reserve(1).map_err(|_| inter_allocation!("reconstruction chunks"))?;
                chunks.push(core::mem::replace(&mut last, open(i + 1)));
            }
        }
        while !tiles(last.extent, last.area) && let Some(prev) = chunks.pop() {
            last = ReconChunk { entries: prev.entries.start..last.entries.end, extent: union(prev.extent, last.extent), area: prev.area + last.area, ..last };
        }
        chunks.try_reserve(1).map_err(|_| inter_allocation!("reconstruction chunks"))?;
        chunks.push(last);
        let mut skipped = false;
        for chunk in chunks.iter_mut() {
            let r = chunk.extent;
            chunk.rect = (r != EMPTY).then(|| splot_recon::PlaneRect::new(r[0], r[1], r[2] - r[0], r[3] - r[1])).transpose()?;
            for i in chunk.entries.clone() {
                let Some(x) = inter(i, &mut chunk.bounds) else { skipped = true; continue; };
                chunk.inter = true;
                let inside = |b: [usize; 4]| r != EMPTY && clipped_rect_is_inside_band(b[0], b[1], b[2], b[3], r[0], r[1], r[2] - r[0], r[3] - r[1], clip[0], clip[1]);
                let colocated = x.luma[2] >= 8 && x.luma[3] >= 8 && x.chroma == x.luma;
                let safe = !x.reads_frame && (!skipped || colocated) && inside(x.luma) && (!x.predict_chroma || inside(x.chroma));
                *prepass.get_mut(i).ok_or_else(invalid_inter_tile_scheduling_state)? = safe;
                chunk.writes |= safe;
                skipped |= !safe;
            }
        }
        Ok(())
    };
    /// Chunks meet only on 8x8 motion-cell edges, so their motion records never overwrite one another whatever order the commit appends them in.
    fn on_motion_grid(r: [usize; 4], [cw, ch]: [usize; 2]) -> bool => r[0].is_multiple_of(8) && r[1].is_multiple_of(8) && (r[2].is_multiple_of(8) || r[2] == cw) && (r[3].is_multiple_of(8) || r[3] == ch);
    fn union(a: [usize; 4], b: [usize; 4]) -> [usize; 4] => [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
    fn tiles(r: [usize; 4], area: usize) -> bool => if r == EMPTY { area == 0 } else { (r[2] - r[0]) * (r[3] - r[1]) == area };
    /// Splits the resolved unit's superblock into chunks, each gated on every inter entry it holds.
    pub(super) fn plan_unit_chunks(row: &mut ReconRow, gate: &RowReferenceGate<'_>, bounds: splot_recon::PlaneRect, slots: usize, chunks: &mut Vec<ReconChunk>) -> Result<()> => {
        chunks.clear();
        let ReconRow { superblocks, entries, slots: leaves, prepass, .. } = row;
        prepass.clear();
        prepass.try_reserve(entries.len()).map_err(|_| inter_allocation!("reconstruction chunk flags"))?;
        prepass.resize(entries.len(), false);
        let Some(sb) = superblocks.first() else { return Ok(()); };
        if superblocks.len() > 1 || entries.get(sb.entries.clone()).is_none() { return Err(invalid_inter_tile_scheduling_state()); }
        let ([cw, ch], origin) = ([bounds.x() + bounds.width(), bounds.y() + bounds.height()], sb.origin);
        let luma = |i: usize| entries[i].publication.luma_tree_block(origin).and_then(|(r, c, w, h)| {
            let ([x0, y0], [x1, y1]) = ([c * 4, r * 4], [(c * 4 + w * 4).min(cw), (r * 4 + h * 4).min(ch)]);
            (x0 < x1 && y0 < y1).then_some([x0, y0, x1, y1])
        });
        let inter = |i: usize, reach: &mut RowReferenceBounds| entries[i].inter(leaves).map(|(resolved, placement)| {
            let shape = InterShape {
                luma: prediction::InterPlacement::luma(entries[i].publication.tree_block(origin)).map(|v| v as usize),
                chroma: placement.chroma_luma().map(|v| v as usize), predict_chroma: placement.predict_chroma(),
                reads_frame: resolved.block.reads_current_frame(),
            };
            gate.include_block(resolved, shape.luma, shape.predict_chroma, reach);
            shape
        });
        plan_chunks(sb.entries.clone(), luma, inter, slots, [cw, ch], prepass, chunks)
    };
    /// With `record`, derives the unit's § 7.22 records that follow from syntax into `row.motion`, in decode order, and marks in
    /// `row.motion_holes` where the records of each block that needs reference samples belong; with no such block the unit's motion is complete.
    pub(super) fn record_syntax_motion['p](
        backend: splot_core::simd::SimdBackend, row: &mut ReconRow, record: bool, facts: &super::compound_path::FrameRefFacts,
        tip_plan: impl Fn() -> Result<&'p super::tip::TipFramePlan>, unit_mvs: &mut Vec<[MotionVector; 2]>, temporal: &TemporalMvContext,
    ) -> Result<()> => {
        let ReconRow { superblocks, entries, slots, motion, motion_holes, .. } = row;
        motion.clear();
        motion_holes.clear();
        let Some(sb) = superblocks.first().filter(|_| record) else { return Ok(()); };
        for (i, entry) in entries.iter().enumerate().take(sb.entries.end).skip(sb.entries.start) {
            let Some((resolved, placement)) = entry.inter(slots) else {
                if let Some(clear) = entry.temporal_clear_record(sb.origin) { motion.push(clear); }
                continue;
            };
            let command = deferred_recon::InterReconCommand::from_resolved(resolved, placement, entry.publication.tree_block(sb.origin));
            if !command.append_syntax_motion(backend, motion, facts, &tip_plan, unit_mvs, temporal)? { motion_holes.push([motion.len(), i]); }
        }
        Ok(())
    };
    /// Reconstructs a chunk into its own surface, or straight into `frame` when the committer runs it,
    /// recording the motion of the blocks whose records need their prediction.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn precompute_chunk[T: ReconSample](
        backend: splot_core::simd::SimdBackend, row: &ReconRow, chunk: &ReconChunk, out: &mut ChunkOutput<T>, frame: Option<&mut CurrentFrameWorkspace<T>>,
        tile_offset: ByteOffset, scratch: &mut deferred_recon::InterReconScratch<T>, block_decoded: &TileBlockDecodedState,
        temporal: &TemporalMvContext, context: &TileDecodeContext<'_, T>,
    ) => {
        let ChunkOutput { surface, temporal: records, spans, error, .. } = out;
        let target = match frame { Some(frame) => Some(CurrentFrameSurface::Frame(frame)), None => surface.as_mut().map(CurrentFrameSurface::OwnedRect) };
        let (Some(sb), Some(mut target)) = (row.superblocks.first(), target) else { *error = Some((chunk.entries.start, invalid_inter_tile_scheduling_state())); return; };
        let surface = &mut target;
        let shared = context.recon(tile_offset, temporal);
        for (i, entry) in row.entries.iter().enumerate().take(chunk.entries.end).skip(chunk.entries.start) {
            let Some((resolved, placement)) = entry.inter(&row.slots).filter(|_| row.prepass.get(i).copied().unwrap_or(false)) else { continue; };
            let command = &deferred_recon::InterReconCommand::from_resolved(resolved, placement, entry.publication.tree_block(sb.origin));
            let (start, owed) = (records.len(), row.owes_pixel_motion(i));
            debug_assert!(chunk.rect.is_some_and(|r| command.prepass_write_is_contained(r, surface.info(), &row.residual_blocks)), "a chunk's leaves write only inside it");
            if let Err(e) = scratch.reconstruct(backend, command, surface, block_decoded, owed.then_some(&mut *records), &row.residual_blocks, &row.residual_coeffs, &shared) {
                records.truncate(start);
                *error = Some((i, e));
                return;
            }
            if owed { spans.push([i, start, records.len()]); }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    type Shape = (Option<[usize; 4]>, Option<InterShape>);

    fn quad(x: usize, y: usize, side: usize, out: &mut Vec<Shape>, leaf: usize) {
        if side == leaf {
            out.push((
                Some([x, y, x + side, y + side]),
                Some(InterShape {
                    luma: [x, y, side, side],
                    chroma: [x, y, side, side],
                    predict_chroma: true,
                    reads_frame: false,
                }),
            ));
            return;
        }
        let h = side / 2;
        for (dx, dy) in [(0, 0), (h, 0), (0, h), (h, h)] {
            quad(x + dx, y + dy, h, out, leaf);
        }
    }

    #[test]
    fn chunks_partition_entries_into_disjoint_gated_rectangles() {
        let mut cases: Vec<(Vec<Shape>, [usize; 2], usize)> = Vec::new();
        for leaf in [256, 128, 64, 32] {
            let mut sb = Vec::new();
            quad(0, 0, 256, &mut sb, leaf);
            cases.push((sb, [256, 256], (256 * 256 / RECON_CHUNK_AREA).max(1)));
        }
        let mut mixed = Vec::new();
        quad(0, 0, 128, &mut mixed, 64);
        mixed[1].1 = None;
        mixed.extend([(Some([128, 0, 256, 256]), None), (None, None)]);
        cases.push((mixed, [256, 256], 4));
        let mut l_shape = Vec::new();
        quad(0, 0, 256, &mut l_shape, 128);
        let mut small = Vec::new();
        quad(128, 0, 128, &mut small, 64);
        l_shape.splice(1..2, small);
        cases.push((l_shape, [256, 200], 4));
        for (shapes, clip, slots) in cases {
            let (mut prepass, mut chunks) = (vec![false; shapes.len()], Vec::new());
            plan_chunks(
                0..shapes.len(),
                |i| shapes[i].0,
                |i, _| shapes[i].1,
                slots,
                clip,
                &mut prepass,
                &mut chunks,
            )
            .unwrap();
            assert!(!chunks.is_empty() && chunks.len() <= slots);
            assert_eq!(
                (
                    chunks[0].entries.start,
                    chunks[chunks.len() - 1].entries.end
                ),
                (0, shapes.len())
            );
            for (a, b) in chunks.iter().zip(chunks.iter().skip(1)) {
                assert_eq!(a.entries.end, b.entries.start);
            }
            for (n, c) in chunks.iter().enumerate() {
                let area = c
                    .entries
                    .clone()
                    .filter_map(|i| shapes[i].0)
                    .map(|r| (r[2] - r[0]) * (r[3] - r[1]))
                    .sum::<usize>();
                assert!(
                    !c.entries.is_empty()
                        && c.rect.map_or(area == 0, |r| r.width() * r.height() == area)
                        && (n + 1 == chunks.len() || on_motion_grid(c.extent, clip))
                );
                assert_eq!(
                    c.inter,
                    c.entries.clone().any(|i| shapes[i].1.is_some()),
                    "every inter entry is in a gated chunk"
                );
                for i in c.entries.clone().filter(|&i| prepass[i]) {
                    let r = c.rect.unwrap();
                    let l = shapes[i].0.unwrap();
                    assert!(
                        c.writes
                            && l[0] >= r.x()
                            && l[1] >= r.y()
                            && l[2] <= r.x() + r.width()
                            && l[3] <= r.y() + r.height()
                    );
                }
                for o in chunks.iter().skip(n + 1) {
                    if let (Some(a), Some(b)) = (c.rect, o.rect) {
                        assert!(
                            a.x() + a.width() <= b.x()
                                || b.x() + b.width() <= a.x()
                                || a.y() + a.height() <= b.y()
                                || b.y() + b.height() <= a.y()
                        );
                    }
                }
            }
        }
        assert_eq!(
            (chunk_slots(64), chunk_slots(32), chunk_slots(16)),
            (4, 1, 1)
        );
    }
}
