// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-row reference admission for reconstruction work.

use splot_core::headers::frame::FrameHeaderCore;
use splot_recon::{DecodedFrameInfo, PlaneId, ReconSample, ReferenceSlot};

use super::super::bawp::bawp_reference_luma_rows;
use super::super::find_mv_stack::{TemporalMvContext, TipReferencePair};
use super::super::mc::{McBlockRect, mc_planes};
use super::super::mv_scaling::PlaneScaling;
use super::super::reference::{compound_last_row, subpel_last_row, warp_last_row};
use super::super::{
    InterReferenceState, MotionVector, PixelReferenceGate, PlacedInterBlock,
    named_pixel_reference_slots,
};
use super::deferred_recon::InterReconCommand;
use super::tile::ReconRow;
use crate::pipeline::inflight::RefFrameSlot;

const MAX_LISTS: usize = 8;

const TIP_FIELD_CELL: usize = 8;

const TIP_MAX_UNIT: usize = 16;

#[derive(Clone, Copy, Default)]
struct ListReach {
    compound: bool,
    warp: Option<[i32; 6]>,
    bawp: u32,
}

/// One parsed row's reference requirement.
#[derive(Clone, Copy, Debug, Default)]
pub struct RowReferenceBounds {
    needs: [u32; MAX_LISTS],
    settle: bool,
}

impl RowReferenceBounds {
    pub(super) fn merge(&mut self, other: Self) {
        for (need, other) in self.needs.iter_mut().zip(other.needs) {
            *need = (*need).max(other);
        }
        self.settle |= other.settle;
    }
}

type ListSlot<'a, T> = (&'a RefFrameSlot<T>, Option<[PlaneScaling; 2]>);

pub(super) struct RowReferenceGate<'a, T: ReconSample> {
    lists: [Option<ListSlot<'a, T>>; MAX_LISTS],
    settle: PixelReferenceGate<'a, T>,
    frame: DecodedFrameInfo,
    temporal: &'a TemporalMvContext,
    tip: Option<TipReferencePair>,
}

impl<'a, T: ReconSample> RowReferenceGate<'a, T> {
    pub(super) fn new(
        reference: &'a InterReferenceState<T>,
        core: &FrameHeaderCore,
        ref_frame_idx: &[u32],
        frame: DecodedFrameInfo,
        temporal: &'a TemporalMvContext,
    ) -> Self {
        let mut lists = [None; MAX_LISTS];
        let frame_size = frame.coded_luma_size();
        for (entry, slot) in lists.iter_mut().zip(ref_frame_idx) {
            *entry = ReferenceSlot::new(*slot as usize)
                .ok()
                .and_then(|slot| reference.frame(slot))
                .map(|slot| {
                    let scalings = (!slot.is_settled())
                        .then(|| PlaneScaling::of_reference_planes(slot.info(), frame_size));
                    (slot, scalings)
                });
        }
        Self {
            lists,
            settle: reference.pixel_reference_gate(named_pixel_reference_slots(core)),
            frame,
            temporal,
            tip: temporal.tip_references(),
        }
    }

    pub(super) fn is_ready(&self) -> bool {
        self.settle.is_ready()
    }

    pub(super) fn bounds_for_row(&self, row: &ReconRow) -> RowReferenceBounds {
        let mut bounds = RowReferenceBounds::default();
        if self.is_ready() {
            return bounds;
        }
        for entry in &row.entries {
            if let Some(super::ReconCommandRef::Inter(command)) = entry.command(&row.slots) {
                self.note_block(command, &mut bounds);
            }
        }
        bounds
    }

    fn note_block(&self, command: &InterReconCommand, bounds: &mut RowReferenceBounds) {
        let placed = command.placed();
        let block = &placed.block;
        if command.is_tip() {
            self.note_tip(placed, command.tip_unit_size(), bounds);
            return;
        }
        let compound = block.ref_frame1.is_some();
        let bawp = if block.bawp.enabled {
            bawp_reference_luma_rows(placed.luma_y(), placed.luma_h(), block.mv.row)
        } else {
            0
        };
        let reach = ListReach {
            compound,
            warp: block.warp_params[0],
            bawp,
        };
        self.note_list(
            bounds,
            block.ref_frame0,
            block.mv,
            placed.motion_compensation_rect(),
            placed.predict_chroma,
            reach,
        );
        if let Some(ref_frame1) = block.ref_frame1 {
            self.note_list(
                bounds,
                ref_frame1,
                block.mv1,
                placed.motion_compensation_rect(),
                placed.predict_chroma,
                ListReach {
                    compound,
                    warp: block.warp_params[1],
                    bawp: 0,
                },
            );
        }
    }

    pub(super) fn tip_bounds(&self, placed: &PlacedInterBlock) -> RowReferenceBounds {
        let mut bounds = RowReferenceBounds::default();
        self.note_tip(placed, TIP_FIELD_CELL, &mut bounds);
        bounds
    }

    fn note_tip(&self, placed: &PlacedInterBlock, unit: usize, bounds: &mut RowReferenceBounds) {
        let Some(references) = self.tip else {
            bounds.settle = true;
            return;
        };
        let base = placed.block.mv;
        let mut batch_mvs = None;
        for band in (0..placed.luma_h()).step_by(unit) {
            let luma_y = placed.luma_y().saturating_add(band);
            let mut furthest = [MotionVector::ZERO; 2];
            let Some(candidate) = self
                .temporal
                .tip_candidate_row(luma_y / TIP_FIELD_CELL, base)
            else {
                bounds.settle = true;
                return;
            };
            for column in (0..placed.luma_w()).step_by(unit) {
                let luma_x = placed.luma_x().saturating_add(column);
                let Some(mvs) = candidate(luma_x / TIP_FIELD_CELL) else {
                    bounds.settle = true;
                    return;
                };
                batch_mvs.get_or_insert(mvs);
                for (reach, candidate) in furthest.iter_mut().zip(mvs) {
                    reach.row = reach.row.max(candidate.row);
                }
            }
            let rect =
                McBlockRect::from_luma_rect(placed.luma_x(), luma_y, placed.luma_w(), TIP_MAX_UNIT);
            let reach = ListReach {
                compound: true,
                ..ListReach::default()
            };
            for (list, mv) in [references.past_ref, references.future_ref]
                .into_iter()
                .zip(furthest)
            {
                self.note_list(bounds, list, mv, rect, placed.predict_chroma, reach);
            }
        }
        let Some(batch_mvs) = batch_mvs else {
            bounds.settle = true;
            return;
        };
        let batch_reach = ListReach {
            compound: true,
            ..ListReach::default()
        };
        for (list, mv) in [references.past_ref, references.future_ref]
            .into_iter()
            .zip(batch_mvs)
        {
            self.note_list(
                bounds,
                list,
                mv,
                placed.motion_compensation_rect(),
                placed.predict_chroma,
                batch_reach,
            );
        }
    }

    fn note_list(
        &self,
        bounds: &mut RowReferenceBounds,
        ref_frame: i8,
        mv: MotionVector,
        rect: McBlockRect,
        predict_chroma: bool,
        reach: ListReach,
    ) {
        let Some((list, &(slot, ref scalings))) =
            usize::try_from(ref_frame).ok().and_then(|list| {
                self.lists
                    .get(list)
                    .and_then(Option::as_ref)
                    .map(|s| (list, s))
            })
        else {
            bounds.settle = true;
            return;
        };
        let Some(scalings) = scalings else {
            return;
        };
        if slot.is_settled() {
            return;
        }
        let Some(rows) = block_published_rows(
            self.frame,
            slot.info(),
            scalings,
            rect,
            predict_chroma,
            mv,
            reach,
        ) else {
            bounds.settle = true;
            return;
        };
        if let Some(entry) = bounds.needs.get_mut(list) {
            *entry = (*entry).max(rows);
        }
    }
}

pub(crate) fn bounds_satisfied<T: ReconSample>(
    reference: &InterReferenceState<T>,
    core: &FrameHeaderCore,
    ref_frame_idx: &[u32],
    bounds: &RowReferenceBounds,
) -> bool {
    if bounds.settle {
        return reference
            .pixel_reference_gate(named_pixel_reference_slots(core))
            .is_ready();
    }
    ref_frame_idx.iter().zip(bounds.needs).all(|(slot, need)| {
        need == 0
            || ReferenceSlot::new(*slot as usize)
                .ok()
                .and_then(|slot| reference.frame(slot))
                .is_none_or(|slot| {
                    slot.is_settled()
                        || slot
                            .progress()
                            .is_some_and(|progress| progress.published_luma_rows() >= need as usize)
                })
    })
}

fn block_published_rows(
    frame: DecodedFrameInfo,
    reference: DecodedFrameInfo,
    scalings: &[PlaneScaling; 2],
    rect: McBlockRect,
    predict_chroma: bool,
    mv: MotionVector,
    reach: ListReach,
) -> Option<u32> {
    let storage_height = reference.storage_luma_size().height() as u32;
    let mut rows = reach.bawp.min(storage_height);
    for (plane, sub_x, sub_y) in mc_planes(frame.pixel_format()) {
        if plane == PlaneId::V || (plane != PlaneId::Y && !predict_chroma) {
            continue;
        }
        let (plane_x, plane_y, width, height) = rect.plane_rect(plane, sub_x, sub_y);
        let scaling = scalings[usize::from(plane != PlaneId::Y)].with_mv(
            plane_x as i32,
            plane_y as i32,
            mv.row,
            mv.col,
            sub_x,
            sub_y,
        );
        let mut last = if reach.compound {
            compound_last_row(scaling.start_y, scaling.step_y, height, scaling.last_y)
        } else {
            subpel_last_row(scaling.start_y, scaling.step_y, height, scaling.last_y)
        };
        if let Some(warp_params) = reach.warp {
            if scaling.is_scaled() {
                return None;
            }
            last = last.max(warp_last_row(
                warp_params,
                (plane_x, plane_y, width, height),
                sub_x,
                sub_y,
                scaling.last_y,
            ));
        }
        let plane_rows = (last.max(0) as u32).saturating_add(1);
        rows = rows.max(plane_rows.saturating_mul(1 << sub_y).min(storage_height));
    }
    Some(rows)
}

#[cfg(test)]
#[path = "row_gate_tests.rs"]
mod tests;
