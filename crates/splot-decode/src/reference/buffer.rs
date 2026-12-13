// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Minimal-tier AV2 § 7.23 reference-frame buffer state.

use splot_core::headers::frame::{
    FrameSize, IDENTITY_GLOBAL_MOTION, RESTRICTED_ORDER_HINT, RefSlotFacts, ReferenceHeaderState,
    SavedGlobalMotionOrderHints, SavedGlobalMotionParams, SlotFrameFilterTaps,
    WienerNsFrameFilterBank,
};
use splot_core::headers::sequence::{MAX_REF_FRAMES, MLayerPresenceMap};
use splot_core::tile::InlineVec;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_recon::{DecodedFrameInfo, ReconSample, ReferenceFrameStore, ReferenceSlot};
use std::sync::Arc;

use crate::error::{DecodeReferenceStateError, Result};
use crate::pipeline::PipelineFrame;
use crate::pipeline::frame_store::FrameStore;
use crate::pipeline::frame_tasks::SplitSample;
use crate::pipeline::inflight::RefFrameSlot;
use crate::prediction::inter::{InterReferenceState, ReferenceMetadata};
use crate::{ReferencePicture, ReferenceSlotState, ReferenceSnapshot};

const NO_LR_FRAME_FILTER_TAPS: SlotFrameFilterTaps = [InlineVec::empty(InlineVec::empty(0)); 3];

#[derive(Clone, Debug)]
pub struct FrameRefUpdate<'a> {
    pub(crate) refresh_frame_flags: u32,
    pub(crate) facts: RefSlotFacts,
    pub(crate) saved_gm: (SavedGlobalMotionOrderHints, SavedGlobalMotionParams),
    pub(crate) lr_banks: [Option<&'a WienerNsFrameFilterBank>; 3],
}

type SavedMotion = [(SavedGlobalMotionOrderHints, SavedGlobalMotionParams); MAX_REF_FRAMES];

pub struct RuntimeReferenceBuffer {
    motion_spare: Option<Arc<SavedMotion>>,
    header: ReferenceHeaderState,
    frame_index: [Option<usize>; MAX_REF_FRAMES],
    output_done: [bool; MAX_REF_FRAMES],
    /// Earlier tap tables, reused once no snapshot holds them.
    lr_frame_filter_spares: Vec<Arc<[SlotFrameFilterTaps]>>,
}

impl RuntimeReferenceBuffer {
    pub fn new(num_ref_frames: usize) -> Result<Self> {
        ReferenceFrameStore::<()>::with_capacity(num_ref_frames)?;
        Ok(Self {
            header: ReferenceHeaderState::empty(num_ref_frames),
            motion_spare: None,
            frame_index: [None; MAX_REF_FRAMES],
            output_done: [false; MAX_REF_FRAMES],
            lr_frame_filter_spares: Vec::new(),
        })
    }
    pub(crate) fn restart(&mut self, mut next: Self) {
        next.motion_spare = self
            .header
            .saved_gm
            .take()
            .or_else(|| self.motion_spare.take());
        if self.len() == next.len() {
            next.lr_frame_filter_spares = core::mem::take(&mut self.lr_frame_filter_spares);
            if let Some(taps) = self.header.lr_frame_filter_taps.take() {
                next.lr_frame_filter_spares.push(taps);
            }
        }
        *self = next;
    }

    pub(crate) fn snapshot(&self, frames: &FrameStore) -> ReferenceSnapshot {
        let slots = (0..self.len())
            .map(
                |i| match (self.header.valid_facts(i), self.frame_index[i]) {
                    (None, None) => ReferenceSlotState::Empty,
                    (None, Some(_)) => ReferenceSlotState::Invalid,
                    (Some(facts), index) => match index.and_then(|index| frames.get(index)) {
                        Some(frame) => ReferenceSlotState::Retained(ReferencePicture {
                            provenance: frame.provenance,
                            embedded_layer_id: EmbeddedLayerId::from_bits(facts.mlayer_id),
                            temporal_layer_id: TemporalLayerId::from_bits(facts.tlayer_id),
                            frame_size: FrameSize::new(facts.width, facts.height),
                            long_term_id: facts.long_term_id,
                            restricted_order_hint: facts.order_hint == RESTRICTED_ORDER_HINT,
                        }),
                        None => ReferenceSlotState::Unavailable,
                    },
                },
            )
            .collect();
        ReferenceSnapshot { slots }
    }
    pub(crate) fn allowed_input_slots(&self) -> Option<u32> {
        self.header.allowed_frames
    }
    pub(crate) fn len(&self) -> usize {
        self.header.active_len()
    }

    pub fn prepare_for_frame(&mut self, obu_type: ObuType, first_picture_in_tu: bool) {
        self.header.prepare_for_frame(obu_type, first_picture_in_tu);
    }

    pub fn note_frame(
        &mut self,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        update: &FrameRefUpdate<'_>,
    ) {
        self.header.note_open_loop_frame(
            EmbeddedLayerId::from_bits(update.facts.mlayer_id),
            obu_type,
            first_picture_in_tu,
            update.refresh_frame_flags,
        );
    }

    pub fn update(
        &mut self,
        frame_index: usize,
        update: &FrameRefUpdate<'_>,
        is_key_or_switch: bool,
    ) {
        let slot_count = self.len();
        self.header
            .apply_refresh(update.refresh_frame_flags, is_key_or_switch, update.facts);
        if self.motion_spare.is_some()
            && update.saved_gm != (IDENTITY_GLOBAL_MOTION.1, IDENTITY_GLOBAL_MOTION.2)
            && let Some(mut spare) = self.motion_spare.take()
            && let Some(table) = Arc::get_mut(&mut spare)
        {
            table.fill((IDENTITY_GLOBAL_MOTION.1, IDENTITY_GLOBAL_MOTION.2));
            self.header.saved_gm = Some(spare);
        }
        self.header.set_saved_gm(
            update.refresh_frame_flags,
            is_key_or_switch,
            update.saved_gm.0,
            update.saved_gm.1,
        );
        for i in 0..slot_count {
            if (update.refresh_frame_flags >> i) & 1 == 0 {
                continue;
            }
            self.frame_index[i] = Some(frame_index);
            self.output_done[i] = false;
            let saved = self.header.lr_filter_taps(i);
            let changed = saved
                .unwrap_or(&NO_LR_FRAME_FILTER_TAPS)
                .iter()
                .zip(update.lr_banks)
                .any(|(saved, bank)| match bank {
                    Some(bank) => saved
                        .iter()
                        .ne(bank.classes.iter().map(|class| &class.coeffs)),
                    None => !saved.is_empty(),
                });
            if changed {
                set_lr_frame_filter_taps(
                    &mut self.header.lr_frame_filter_taps,
                    &mut self.lr_frame_filter_spares,
                    slot_count,
                    i,
                    update,
                );
            }
        }
    }

    pub fn note_show_existing(&mut self) {
        self.header.advance_counter();
    }

    pub fn invalidate_all(&mut self) {
        self.header.invalidate_all();
    }

    pub fn restrict_references_for_switch(
        &mut self,
        current_layer: EmbeddedLayerId,
        presence: MLayerPresenceMap,
    ) -> Vec<usize> {
        let mask = self.header.restrict_for_switch(current_layer, presence);
        (0..self.len()).filter(|&i| (mask >> i) & 1 != 0).collect()
    }
    pub(crate) fn retains_hidden_long_term_reference(
        &self,
        long_term_id: u32,
        frame_index: usize,
    ) -> bool {
        (0..self.len()).any(|i| {
            self.frame_index[i] == Some(frame_index)
                && self.header.valid_facts(i).is_some_and(|facts| {
                    facts.long_term_id == Some(long_term_id)
                        && !facts.immediate_output_frame
                        && !facts.implicit_output_frame
                })
        })
    }

    #[inline(never)]
    pub(crate) fn state<T: SplitSample>(
        &self,
        frames: &FrameStore,
    ) -> Result<InterReferenceState<T>> {
        self.state_from(|slot, frame_index| {
            if frame_index >= frames.len() {
                return Err(DecodeReferenceStateError::FrameIndexOutOfRange {
                    slot,
                    frame_index,
                    frame_count: frames.len(),
                }
                .into());
            }
            let frame = frames
                .get(frame_index)
                .ok_or(DecodeReferenceStateError::MissingFrame { slot })?;
            Ok((T::slot(frame)?, Some(frame)))
        })
    }

    /// [`Self::state`] over `u16` frames returned by `lookup(slot, frame_index)`.
    pub fn state_from_u16<'a>(
        &self,
        lookup: &mut dyn FnMut(
            usize,
            usize,
        ) -> Result<(RefFrameSlot<u16>, Option<&'a PipelineFrame>)>,
    ) -> Result<InterReferenceState<u16>> {
        self.state_from(lookup)
    }

    fn state_from<'a, T: ReconSample>(
        &self,
        mut lookup: impl FnMut(usize, usize) -> Result<(RefFrameSlot<T>, Option<&'a PipelineFrame>)>,
    ) -> Result<InterReferenceState<T>> {
        let num = self.len();
        let mut state = InterReferenceState::with_slot_count(num)?;
        state.header_state = self.header.clone();
        for i in 0..num {
            let Some(facts) = self.header.valid_facts(i) else {
                state.push_runtime_handles(i, None)?;
                continue;
            };
            let frame_index =
                self.frame_index[i].ok_or(DecodeReferenceStateError::MissingFrame { slot: i })?;
            let (reference_frame, frame) = lookup(i, frame_index)?;
            let reference_slot = ReferenceSlot::new(i)?;
            ensure_slot_matches_frame(i, facts, frame_index, reference_frame.info())?;
            state.push_runtime_handles(i, frame)?;
            state.put(reference_slot, reference_frame)?;
        }
        Ok(state)
    }

    pub fn retains(&self, frame_index: usize) -> bool {
        (0..self.len()).any(|i| self.header.is_valid(i) && self.frame_index[i] == Some(frame_index))
    }

    pub fn frame_index_for_slot(&self, slot: u32) -> Result<usize> {
        let slot_index = usize::try_from(slot).unwrap_or(usize::MAX);
        if slot_index >= self.len() {
            return Err(DecodeReferenceStateError::SlotOutOfRange {
                slot: slot_index,
                slot_count: self.len(),
            }
            .into());
        }
        if !self.header.is_valid(slot_index) {
            return Err(DecodeReferenceStateError::MissingFrame { slot: slot_index }.into());
        }
        self.frame_index[slot_index]
            .ok_or_else(|| DecodeReferenceStateError::MissingFrame { slot: slot_index }.into())
    }

    pub fn mark_sef_derive_output(&mut self, slot: u32, source_already_output: bool) -> Result<()> {
        let slot_index = usize::try_from(slot).unwrap_or(usize::MAX);
        let slot_count = self.len();
        if slot_index >= slot_count {
            return Err(DecodeReferenceStateError::SlotOutOfRange {
                slot: slot_index,
                slot_count,
            }
            .into());
        }
        let Some(facts) = self.header.valid_facts(slot_index) else {
            return Err(DecodeReferenceStateError::MissingFrame { slot: slot_index }.into());
        };
        if source_already_output
            || self.output_done[slot_index]
            || facts.implicit_output_frame
            || facts.immediate_output_frame
        {
            return Err(DecodeReferenceStateError::ShowExistingFrameIneligible {
                slot: slot_index,
            }
            .into());
        }
        self.output_done[slot_index] = true;
        Ok(())
    }
}

#[cold]
#[inline(never)]
fn set_lr_frame_filter_taps(
    table: &mut Option<Arc<[SlotFrameFilterTaps]>>,
    spares: &mut Vec<Arc<[SlotFrameFilterTaps]>>,
    slot_count: usize,
    slot: usize,
    update: &FrameRefUpdate<'_>,
) {
    if table.as_mut().and_then(Arc::get_mut).is_none() {
        let free = spares.iter_mut().enumerate().find_map(|(index, spare)| {
            let taps = Arc::get_mut(spare).filter(|taps| taps.len() == slot_count)?;
            if let Some(old) = table.as_deref() {
                taps.copy_from_slice(old);
            } else {
                taps.fill(NO_LR_FRAME_FILTER_TAPS);
            }
            Some(index)
        });
        let fresh = match (free, table.as_deref()) {
            (Some(index), _) => spares.swap_remove(index),
            (None, Some(old)) => Arc::from(old),
            (None, None) => core::iter::repeat_n(NO_LR_FRAME_FILTER_TAPS, slot_count).collect(),
        };
        if let Some(previous) = table.replace(fresh) {
            spares.push(previous);
        }
    }
    if let Some(taps) = table
        .as_mut()
        .and_then(Arc::get_mut)
        .and_then(|taps| taps.get_mut(slot))
    {
        for (plane, bank) in taps.iter_mut().zip(update.lr_banks) {
            plane.truncate(0);
            if let Some(bank) = bank {
                plane.extend_within(bank.classes.iter().map(|class| class.coeffs));
            }
        }
    }
}

fn ensure_slot_matches_frame(
    slot_index: usize,
    facts: &RefSlotFacts,
    frame_index: usize,
    info: DecodedFrameInfo,
) -> core::result::Result<(), DecodeReferenceStateError> {
    let size = info.coded_luma_size();
    let expected_width = facts.width;
    let expected_height = facts.height;
    let actual_width = size.width();
    let actual_height = size.height();
    if u32::try_from(actual_width) != Ok(expected_width)
        || u32::try_from(actual_height) != Ok(expected_height)
    {
        return Err(DecodeReferenceStateError::FrameSizeMismatch {
            slot: slot_index,
            frame_index,
            expected_width,
            expected_height,
            actual_width,
            actual_height,
        });
    }
    Ok(())
}

/// One entry per reference slot (`<= MAX_REF_FRAMES`).
pub type RefSlots<T> = splot_core::tile::InlineVec<T, MAX_REF_FRAMES>;

impl ReferenceMetadata {
    fn push_runtime_handles(
        &mut self,
        slot: usize,
        frame: Option<&PipelineFrame>,
    ) -> core::result::Result<(), DecodeReferenceStateError> {
        let full = || DecodeReferenceStateError::SlotOutOfRange {
            slot,
            slot_count: MAX_REF_FRAMES,
        };
        self.ref_frame_cdfs
            .push(frame.map(|frame| frame.frame_cdfs.clone()))
            .ok_or_else(full)?;
        self.ref_ccso_headers
            .push(frame.and_then(|frame| frame.ccso_header.clone()))
            .ok_or_else(full)?;
        self.ref_ccso_unit_grids
            .push(frame.map(|frame| frame.ccso_grid.clone()))
            .ok_or_else(full)?;
        self.ref_segment_ids
            .push(frame.map(|frame| frame.segment_ids.clone()))
            .ok_or_else(full)?;
        self.ref_motion_fields
            .push(frame.map(|frame| frame.motion_field.clone()))
            .ok_or_else(full)
    }
}

#[cfg(test)]
#[path = "buffer_tests.rs"]
mod tests;
